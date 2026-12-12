use directories::UserDirs;
use glob::{MatchOptions, Pattern, glob};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::thread;

const MAX_RESOLVER_WORKERS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshConnection {
    pub alias: String,
    pub host_name: String,
    pub user: String,
    pub port: u16,
    pub proxy_jump: Option<String>,
}

impl SshConnection {
    pub fn destination(&self) -> String {
        format!("{}@{}:{}", self.user, self.host_name, self.port)
    }
}

#[derive(Debug, Clone)]
pub struct SshConfigImport {
    pub config_path: PathBuf,
    pub connections: Vec<SshConnection>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum SshImportProgress {
    HostsFound {
        config_path: PathBuf,
        deferred: Vec<(usize, String)>,
    },
    HostResolved(usize, SshConnection),
}

#[derive(Default)]
struct HostDiscovery {
    aliases: Vec<String>,
    seen_aliases: HashSet<String>,
    visited: HashSet<PathBuf>,
    exec_scopes: Vec<ExecScope>,
}

enum ExecScope {
    AnyHost,
    OriginalHost {
        patterns: Vec<(bool, Pattern)>,
        negated: bool,
    },
}

impl ExecScope {
    fn may_run_for(&self, alias: &str) -> bool {
        let Self::OriginalHost { patterns, negated } = self else {
            return true;
        };
        // OpenSSH may interpret destinations such as user@host or ssh://host.
        if !alias.bytes().all(is_hostname_byte) {
            return true;
        }
        let options = MatchOptions {
            case_sensitive: false,
            ..MatchOptions::new()
        };
        let mut matched = false;
        for (excluded, pattern) in patterns {
            if pattern.matches_with(alias, options) {
                if *excluded {
                    return *negated;
                }
                matched = true;
            }
        }
        matched != *negated
    }
}

pub fn import_default_ssh_config() -> Result<SshConfigImport, String> {
    import_default_config(false, None)
}

pub fn import_default_ssh_config_with_progress(
    report: impl Fn(SshImportProgress) + Sync,
) -> Result<SshConfigImport, String> {
    import_default_config(true, Some(&report))
}

fn import_default_config(
    defer_exec: bool,
    report: Option<&(dyn Fn(SshImportProgress) + Sync)>,
) -> Result<SshConfigImport, String> {
    let user_dirs = UserDirs::new().ok_or_else(|| "无法确定当前用户的主目录".to_string())?;
    let home_dir = user_dirs.home_dir();
    let config_path = home_dir.join(".ssh").join("config");
    import_ssh_config(&config_path, home_dir, defer_exec, report)
}

fn import_ssh_config(
    config_path: &Path,
    home_dir: &Path,
    defer_exec: bool,
    report: Option<&(dyn Fn(SshImportProgress) + Sync)>,
) -> Result<SshConfigImport, String> {
    if !config_path.is_file() {
        return Err(format!("未找到 SSH 配置文件：{}", config_path.display()));
    }

    let HostDiscovery {
        aliases,
        exec_scopes,
        ..
    } = discover_host_aliases(config_path, home_dir)?;
    if aliases.is_empty() {
        return Err(format!(
            "SSH 配置文件中没有可导入的具体 Host 别名：{}",
            config_path.display()
        ));
    }
    let (deferred, immediate): (Vec<_>, Vec<_>) =
        aliases.into_iter().enumerate().partition(|(_, alias)| {
            defer_exec && exec_scopes.iter().any(|scope| scope.may_run_for(alias))
        });
    let has_deferred = !deferred.is_empty();
    if let Some(report) = report {
        report(SshImportProgress::HostsFound {
            config_path: config_path.to_owned(),
            deferred,
        });
    }

    let workers = if !defer_exec && !exec_scopes.is_empty() {
        1
    } else {
        thread::available_parallelism()
            .map_or(1, usize::from)
            .min(MAX_RESOLVER_WORKERS)
            .min(immediate.len())
    };
    let resolved = resolve_aliases(&immediate, workers, |index, alias| {
        let result = resolve_connection(config_path, alias);
        if let (Some(report), Ok(connection)) = (report, &result) {
            report(SshImportProgress::HostResolved(index, connection.clone()));
        }
        result
    });
    let mut connections = Vec::new();
    let mut warnings = Vec::new();
    for ((_, alias), result) in immediate.into_iter().zip(resolved) {
        match result {
            Ok(connection) => connections.push(connection),
            Err(error) => warnings.push(format!("{alias}: {error}")),
        }
    }

    if connections.is_empty() && !has_deferred {
        let details = warnings
            .first()
            .map(|warning| format!(": {warning}"))
            .unwrap_or_default();
        return Err(format!("OpenSSH 无法解析任何 Host 别名{details}"));
    }

    Ok(SshConfigImport {
        config_path: config_path.to_owned(),
        connections,
        warnings,
    })
}

fn resolve_aliases(
    aliases: &[(usize, String)],
    workers: usize,
    resolve: impl Fn(usize, &str) -> Result<SshConnection, String> + Sync,
) -> Vec<Result<SshConnection, String>> {
    if workers <= 1 {
        return aliases
            .iter()
            .map(|(index, alias)| resolve(*index, alias))
            .collect();
    }

    // Let each worker take the next available alias and fill its original slot.
    let mut results = vec![None; aliases.len()];
    let pending = Mutex::new(aliases.iter().zip(&mut results));
    let run_worker = || loop {
        let next = pending.lock().expect("SSH 导入队列锁异常").next();
        let Some(((index, alias), result)) = next else {
            break;
        };
        *result = Some(resolve(*index, alias));
    };
    thread::scope(|scope| {
        for _ in 1..workers {
            if thread::Builder::new()
                .spawn_scoped(scope, run_worker)
                .is_err()
            {
                break;
            }
        }
        run_worker();
    });

    results
        .into_iter()
        .map(|result| result.expect("SSH 导入任务未完成"))
        .collect()
}

fn discover_host_aliases(config_path: &Path, home_dir: &Path) -> Result<HostDiscovery, String> {
    let include_root = config_path.parent().unwrap_or(home_dir);
    let mut discovery = HostDiscovery::default();
    discover_file(config_path, home_dir, include_root, true, &mut discovery)?;
    Ok(discovery)
}

fn discover_file(
    path: &Path,
    home_dir: &Path,
    include_root: &Path,
    required: bool,
    discovery: &mut HostDiscovery,
) -> Result<(), String> {
    let canonical = match path.canonicalize() {
        Ok(path) => path,
        Err(error) if !required && error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("无法打开 {}：{error}", path.display())),
    };
    if !discovery.visited.insert(canonical.clone()) {
        return Ok(());
    }

    let contents = fs::read_to_string(&canonical)
        .map_err(|error| format!("无法读取 {}：{error}", canonical.display()))?;
    for line in contents.lines() {
        let Some((keyword, values)) = parse_directive(line) else {
            continue;
        };
        match keyword.as_str() {
            "host" => {
                for alias in values.into_iter().filter(|value| is_concrete_alias(value)) {
                    if discovery.seen_aliases.insert(alias.clone()) {
                        discovery.aliases.push(alias);
                    }
                }
            }
            "match" => {
                if let Some(scope) = match_exec_scope(&values) {
                    discovery.exec_scopes.push(scope);
                }
            }
            "include" => {
                for pattern in values {
                    // OpenSSH may expand paths that discovery cannot inspect.
                    if pattern.contains("${")
                        || pattern.replace("%d", "").contains('%')
                        || (pattern.starts_with('~')
                            && !pattern.starts_with("~/")
                            && !pattern.starts_with("~\\"))
                    {
                        discovery.exec_scopes.push(ExecScope::AnyHost);
                    }
                    for included in expand_include(&pattern, home_dir, include_root)? {
                        discover_file(&included, home_dir, include_root, false, discovery)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn match_exec_scope(values: &[String]) -> Option<ExecScope> {
    let mut guard = None;
    let mut criteria = values.iter().map(String::as_str);
    while let Some(token) = criteria.next() {
        let (name, inline_argument) = token
            .split_once('=')
            .map_or((token, None), |(name, argument)| (name, Some(argument)));
        let (name, negated) = name
            .strip_prefix('!')
            .map_or((name, false), |name| (name, true));
        match name.to_ascii_lowercase().as_str() {
            // OpenSSH only skips exec when a preceding criterion fails.
            "exec" => return Some(guard.unwrap_or(ExecScope::AnyHost)),
            "canonical" | "final" | "all" => {}
            "originalhost" => {
                let argument = inline_argument.or_else(|| criteria.next());
                if guard.is_none() {
                    guard = argument.and_then(|patterns| original_host_scope(patterns, negated));
                }
            }
            "host" | "user" | "localuser" | "localnetwork" | "tagged" | "command" | "version"
            | "sessiontype" => {
                if inline_argument.is_none() {
                    criteria.next();
                }
            }
            _ => {
                // An unfamiliar criterion may change how following tokens are parsed.
                return criteria
                    .any(|token| {
                        token
                            .trim_start_matches('!')
                            .split('=')
                            .next()
                            .is_some_and(|name| name.eq_ignore_ascii_case("exec"))
                    })
                    .then_some(ExecScope::AnyHost);
            }
        }
    }
    None
}

fn original_host_scope(patterns: &str, negated: bool) -> Option<ExecScope> {
    let patterns = patterns
        .split(',')
        .map(|pattern| {
            let (pattern, excluded) = pattern
                .strip_prefix('!')
                .map_or((pattern, false), |pattern| (pattern, true));
            if pattern.is_empty()
                || !pattern
                    .bytes()
                    .all(|byte| is_hostname_byte(byte) || matches!(byte, b'*' | b'?'))
            {
                return None;
            }
            Pattern::new(pattern)
                .ok()
                .map(|pattern| (excluded, pattern))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(ExecScope::OriginalHost { patterns, negated })
}

fn is_hostname_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')
}

fn parse_directive(line: &str) -> Option<(String, Vec<String>)> {
    let line = strip_comment(line).trim();
    if line.is_empty() {
        return None;
    }
    let key_end = line
        .char_indices()
        .find_map(|(index, character)| {
            (character.is_whitespace() || character == '=').then_some(index)
        })
        .unwrap_or(line.len());
    let keyword = line[..key_end].to_ascii_lowercase();
    let values = split_words(line[key_end..].trim_start_matches([' ', '\t', '=']));
    Some((keyword, values))
}

fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        match (quote, character) {
            (Some(active), current) if active == current => quote = None,
            (None, '\'' | '"') => quote = Some(character),
            (None, '#') => return &line[..index],
            _ => {}
        }
    }
    line
}

fn split_words(value: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        match (quote, character) {
            (Some(active), current_quote) if active == current_quote => quote = None,
            (None, '\'' | '"') => quote = Some(character),
            (None, current_character) if current_character.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            (_, '\\') => {
                if characters.peek().is_some_and(|next| {
                    next.is_whitespace() || matches!(next, '\'' | '"' | '#' | '\\')
                }) {
                    current.push(characters.next().expect("已确认下一个字符存在"));
                } else {
                    current.push(character);
                }
            }
            _ => current.push(character),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn is_concrete_alias(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with(['!', '-'])
        && !value.chars().any(|character| {
            character.is_whitespace() || matches!(character, '*' | '?' | '[' | ']')
        })
}

fn expand_include(
    pattern: &str,
    home_dir: &Path,
    include_root: &Path,
) -> Result<Vec<PathBuf>, String> {
    let home = home_dir.to_string_lossy();
    let expanded = pattern.replace("%d", &home);
    let expanded = if expanded == "~" {
        home_dir.to_owned()
    } else if let Some(relative) = expanded
        .strip_prefix("~/")
        .or_else(|| expanded.strip_prefix("~\\"))
    {
        home_dir.join(relative)
    } else {
        let path = PathBuf::from(expanded);
        if path.is_absolute() {
            path
        } else {
            include_root.join(path)
        }
    };

    let pattern = expanded.to_string_lossy();
    let mut matches = glob(&pattern)
        .map_err(|error| format!("SSH Include 模式无效 {pattern}：{error}"))?
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    matches.sort();
    Ok(matches)
}

pub fn resolve_connection(config_path: &Path, alias: &str) -> Result<SshConnection, String> {
    let mut command = Command::new("ssh");
    command
        .args(["-G", "-F"])
        .arg(config_path)
        .arg("--")
        .arg(alias);

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let output = command
        .output()
        .map_err(|error| format!("无法运行 OpenSSH：{error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = stderr.trim();
        return Err(if message.is_empty() {
            format!("ssh -G 已退出，状态为 {}", output.status)
        } else {
            message.to_string()
        });
    }
    let output = String::from_utf8(output.stdout)
        .map_err(|_| "OpenSSH 返回的连接数据不是有效的 UTF-8".to_string())?;
    parse_effective_config(alias, &output)
}

fn parse_effective_config(alias: &str, output: &str) -> Result<SshConnection, String> {
    let mut host_name = None;
    let mut user = None;
    let mut port = None;
    let mut proxy_jump = None;
    for line in output.lines() {
        let Some((keyword, value)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let value = value.trim();
        match keyword.to_ascii_lowercase().as_str() {
            "hostname" if host_name.is_none() => host_name = Some(value.to_string()),
            "user" if user.is_none() => user = Some(value.to_string()),
            "port" if port.is_none() => port = value.parse::<u16>().ok(),
            "proxyjump" if proxy_jump.is_none() && !value.eq_ignore_ascii_case("none") => {
                proxy_jump = Some(value.to_string());
            }
            _ => {}
        }
    }

    Ok(SshConnection {
        alias: alias.to_string(),
        host_name: host_name.unwrap_or_else(|| alias.to_string()),
        user: user.ok_or_else(|| "OpenSSH 未返回用户名".to_string())?,
        port: port.ok_or_else(|| "OpenSSH 未返回有效端口".to_string())?,
        proxy_jump,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_effective_connection_and_proxy_jump() {
        let connection = parse_effective_config(
            "private-app",
            "host private-app\nhostname 10.20.0.15\nuser deploy\nport 2202\nproxyjump bastion,edge\n",
        )
        .unwrap();
        assert_eq!(connection.alias, "private-app");
        assert_eq!(connection.host_name, "10.20.0.15");
        assert_eq!(connection.user, "deploy");
        assert_eq!(connection.port, 2202);
        assert_eq!(connection.proxy_jump.as_deref(), Some("bastion,edge"));
    }

    #[test]
    fn discovers_concrete_aliases_from_includes() {
        let root = std::env::temp_dir().join(format!("portweave-{}", uuid::Uuid::new_v4()));
        let ssh_dir = root.join(".ssh");
        let includes = ssh_dir.join("config.d");
        fs::create_dir_all(&includes).unwrap();
        fs::write(
            ssh_dir.join("config"),
            "Host *\n  ServerAliveInterval 30\nInclude config.d/*.conf\nHost direct !blocked *.wild\n",
        )
        .unwrap();
        fs::write(
            includes.join("servers.conf"),
            "Host jump app\n  User deploy\n",
        )
        .unwrap();

        let config_path = ssh_dir.join("config");
        let discovery = discover_host_aliases(&config_path, &root).unwrap();
        assert_eq!(discovery.aliases, ["jump", "app", "direct"]);
        assert!(discovery.exec_scopes.is_empty());

        fs::write(
            includes.join("servers.conf"),
            "Host jump app\n  User deploy\nMatch final originalhost APP !ExEc=\"helper command\"\n",
        )
        .unwrap();
        let discovery = discover_host_aliases(&config_path, &root).unwrap();
        assert_eq!(discovery.aliases, ["jump", "app", "direct"]);
        let [scope] = discovery.exec_scopes.as_slice() else {
            panic!("应发现 Include 中的 Match exec");
        };
        assert!(scope.may_run_for("app"));
        assert!(!scope.may_run_for("jump"));
        assert!(!scope.may_run_for("direct"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn classifies_exec_using_only_originalhost_criteria_before_the_command() {
        let scope = match_exec_scope(&split_words(
            "user deploy originalhost build*,!build-local,test? exec 'helper command'",
        ))
        .unwrap();
        assert!(scope.may_run_for("BUILD-01"));
        assert!(scope.may_run_for("test1"));
        assert!(!scope.may_run_for("build-local"));
        assert!(!scope.may_run_for("direct"));

        let scope = match_exec_scope(&split_words("!originalhost direct exec 'helper'")).unwrap();
        assert!(!scope.may_run_for("direct"));
        assert!(scope.may_run_for("build-01"));

        for criteria in [
            "exec 'helper' originalhost direct",
            "host direct exec 'helper'",
        ] {
            assert!(
                match_exec_scope(&split_words(criteria))
                    .unwrap()
                    .may_run_for("build-01")
            );
        }
        assert!(match_exec_scope(&split_words("user exec")).is_none());
    }

    #[test]
    fn an_import_with_only_deferred_hosts_lists_them_without_running_ssh() {
        let root = std::env::temp_dir().join(format!("portweave-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let config_path = root.join("config");
        fs::write(
            &config_path,
            "Host first second\nMatch exec \"helper must not run during import\"\n",
        )
        .unwrap();

        let listed = Mutex::new(Vec::new());
        let result = import_ssh_config(
            &config_path,
            &root,
            true,
            Some(&|progress| {
                let SshImportProgress::HostsFound { deferred, .. } = progress else {
                    panic!("延迟解析的连接不应在导入期间解析");
                };
                *listed.lock().unwrap() = deferred;
            }),
        )
        .unwrap();

        assert_eq!(
            listed.into_inner().unwrap(),
            [(0, "first".into()), (1, "second".into())]
        );
        assert!(result.connections.is_empty());
        assert!(result.warnings.is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resolves_aliases_concurrently_in_discovery_order_with_errors() {
        let aliases = [(1, "first"), (4, "broken"), (5, "last")]
            .map(|(index, alias)| (index, alias.to_owned()));
        let (second_started, second_ready) = std::sync::mpsc::channel();
        let second_ready = Mutex::new(second_ready);
        let resolved = resolve_aliases(&aliases, 2, |index, alias| {
            assert!(
                aliases
                    .iter()
                    .any(|entry| entry.0 == index && entry.1 == alias)
            );
            if alias == "first" {
                second_ready
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("第二个别名应在第一个别名完成前开始解析");
            }
            if alias == "broken" {
                second_started.send(()).unwrap();
                return Err("解析失败".to_owned());
            }
            parse_effective_config(alias, "user deploy\nport 22\n")
        });

        assert_eq!(resolved[0].as_ref().unwrap().alias, "first");
        assert_eq!(resolved[1].as_ref().unwrap_err(), "解析失败");
        assert_eq!(resolved[2].as_ref().unwrap().alias, "last");
    }

    #[test]
    fn parses_equals_quotes_and_comments() {
        assert_eq!(
            parse_directive("Host = \"app server\" api # comment"),
            Some(("host".into(), vec!["app server".into(), "api".into()]))
        );
        assert_eq!(
            parse_directive("Include C:\\Users\\jack\\.ssh\\config.d\\*.conf"),
            Some((
                "include".into(),
                vec!["C:\\Users\\jack\\.ssh\\config.d\\*.conf".into()]
            ))
        );
    }
}
