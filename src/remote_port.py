"""Linux remote-forward inspection. Input is provided by PortWeave, never by a shell."""
import collections
import datetime
import json
import os
import signal
import socket
import sys
import time


def process_info(pid):
    base = '/proc/' + str(pid)
    stat = open(base + '/stat').read()
    fields = stat[stat.rfind(')') + 2:].split()
    uid = os.stat(base).st_uid
    title = open(base + '/cmdline', 'rb').read(4096).replace(b'\0', b' ').decode('utf-8', 'replace').strip()
    comm = open(base + '/comm').read().strip()
    exe = os.readlink(base + '/exe')
    start_ticks = int(fields[19])
    boot = next(int(line.split()[1]) for line in open('/proc/stat') if line.startswith('btime '))
    started = datetime.datetime.fromtimestamp(boot + start_ticks / os.sysconf('SC_CLK_TCK'), datetime.timezone.utc).isoformat()
    sockets = set()
    for fd in os.listdir(base + '/fd'):
        try:
            link = os.readlink(base + '/fd/' + fd)
            if link.startswith('socket:['):
                sockets.add(link[8:-1])
        except FileNotFoundError:
            pass
    # Do not return command-line arguments: these may contain credentials.
    return {'pid': pid, 'uid': uid, 'comm': comm, 'exe': exe,
            'start_ticks': start_ticks, 'started': started}, sockets, title


def tcp_rows():
    result = []
    for name, family in (('tcp', socket.AF_INET), ('tcp6', socket.AF_INET6)):
        path = '/proc/net/' + name
        if not os.path.exists(path):
            continue
        for line in open(path).readlines()[1:]:
            fields = line.split()
            address, port = fields[1].split(':')
            raw = bytes.fromhex(address)
            raw = b''.join(raw[i:i + 4][::-1] for i in range(0, len(raw), 4))
            result.append({'address': socket.inet_ntop(family, raw), 'port': int(port, 16),
                           'inode': fields[9], 'state': fields[3]})
    return result


def inspect(port):
    if sys.platform != 'linux':
        raise RuntimeError('目前仅支持 Linux 远端的 /proc 端口检查')
    rows = tcp_rows()
    listeners = [row for row in rows if row['port'] == port and row['state'] == '0A']
    listeners.sort(key=lambda row: (row['address'], row['inode']))
    wanted = {row['inode'] for row in listeners}
    owners, covered, blockers = [], set(), []
    login_uid = int(os.environ.get('SUDO_UID', os.getuid()))
    for item in os.listdir('/proc'):
        if not item.isdigit():
            continue
        pid = int(item)
        try:
            info, sockets, title = process_info(pid)
        except (OSError, ValueError):
            continue
        owned = sockets & wanted
        if not owned:
            continue
        covered.update(owned)
        other_ports = sorted({row['port'] for row in rows
                              if row['inode'] in sockets and row['state'] == '0A' and row['port'] != port})
        connections = collections.Counter(row['state'] for row in rows
                                          if row['inode'] in sockets and row['port'] == port and row['state'] != '0A')
        is_session = (info['comm'] in ('sshd', 'sshd-session')
                      and os.path.basename(info['exe']) in ('sshd', 'sshd-session')
                      and title.startswith('sshd: ') and '[' not in title)
        info.update({'other_ports': other_ports, 'connections': sum(connections.values()),
                     'close_wait': connections.get('08', 0), 'is_ssh_session': is_session})
        owners.append(info)
    owners.sort(key=lambda owner: owner['pid'])
    for owner in owners:
        try:
            task_dir = '/proc/' + str(owner['pid']) + '/task'
            children = set()
            for tid in os.listdir(task_dir):
                children.update(int(pid) for pid in open(task_dir + '/' + tid + '/children').read().split())
            owner['children'] = sorted(children)
        except OSError:
            owner['children'] = []
            blockers.append('无法核对该会话的任务子进程，不能安全关闭')
        if not owner['is_ssh_session']:
            blockers.append('占用者不是可识别的 SSH 转发会话，不能在此关闭')
        if owner['uid'] != login_uid:
            blockers.append('占用进程不属于当前 SSH 登录用户')
        if owner['other_ports']:
            blockers.append('该会话还监听其他端口，不能只为释放此端口而关闭')
        if owner['children']:
            blockers.append('该会话有任务或 shell 子进程，不能在此关闭')
    if wanted - covered:
        blockers.append('无法读取全部占用进程；需要远端允许免交互 sudo 或相应的 /proc 权限')
    if len(owners) != 1 and listeners:
        blockers.append('端口占用涉及多个进程或无法唯一识别，需要人工排查')
    if not hasattr(os, 'pidfd_open') or not hasattr(signal, 'pidfd_send_signal'):
        blockers.append('远端 Python 不支持 pidfd，不能安全核对并关闭进程')
    boot_id = open('/proc/sys/kernel/random/boot_id').read().strip()
    identity = {'boot_id': boot_id, 'port': port, 'login_uid': login_uid, 'listeners': listeners,
                'processes': [{key: owner[key] for key in
                               ('pid', 'uid', 'comm', 'exe', 'start_ticks', 'other_ports', 'children', 'is_ssh_session')}
                              for owner in owners]}
    return {'version': 1, 'port': port, 'listeners': listeners, 'processes': owners,
            'blockers': list(dict.fromkeys(blockers)),
            'can_terminate': bool(listeners) and not blockers, 'identity': identity}


def terminate(request):
    expected = request['expected']
    if not expected.get('can_terminate') or len(expected.get('processes', [])) != 1:
        raise RuntimeError('缺少可关闭进程的检查结果，请重新检查并确认')
    pid = expected['processes'][0]['pid']
    # Open a kernel process handle before reinspection; never signal a reused PID.
    fd = os.pidfd_open(pid)
    try:
        current = inspect(request['port'])
        if not current['can_terminate'] or current['identity'] != expected['identity']:
            raise RuntimeError('端口占用或进程已变化，请重新检查并再次确认')
        signal.pidfd_send_signal(fd, signal.SIGTERM)
    finally:
        os.close(fd)
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        if not any(row['port'] == request['port'] and row['state'] == '0A' for row in tcp_rows()):
            return {'released': True}
        time.sleep(0.2)
    raise RuntimeError('已发送正常终止请求，但端口仍有监听；请重新检查，不会强制结束其他进程')


def main(request):
    try:
        port = request['port']
        if not isinstance(port, int) or isinstance(port, bool) or not 1 <= port <= 65535:
            raise RuntimeError('端口无效')
        if request['operation'] == 'inspect':
            result = inspect(port)
        elif request['operation'] == 'terminate':
            result = terminate(request)
        else:
            raise RuntimeError('不支持的操作')
        print(json.dumps({'ok': True, 'result': result}, ensure_ascii=False))
    except Exception as error:
        # Never include paths, arbitrary exception text, or command arguments in output.
        if isinstance(error, RuntimeError):
            message = str(error)
        elif isinstance(error, PermissionError):
            message = '远端权限不足，无法检查或关闭此进程'
        elif isinstance(error, (FileNotFoundError, ProcessLookupError)):
            message = '进程已退出或远端缺少 /proc，请重新检查'
        else:
            message = '远端检查失败（' + type(error).__name__ + '），请重新检查'
        print(json.dumps({'ok': False, 'error': message}, ensure_ascii=False))
