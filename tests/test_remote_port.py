"""Safety checks for the embedded remote helper; never signal a real process."""
import contextlib
import copy
import importlib.util
import io
import json
from pathlib import Path
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('remote_port', Path(__file__).parents[1] / 'src' / 'remote_port.py')
helper = importlib.util.module_from_spec(spec)
spec.loader.exec_module(helper)


class RemotePortTests(unittest.TestCase):
    def setUp(self):
        self.rows = [{'address': '127.0.0.1', 'port': 17897, 'inode': '100', 'state': '0A'},
                     {'address': '127.0.0.1', 'port': 17897, 'inode': '101', 'state': '08'}]
        self.info = {'pid': 123, 'uid': 1000, 'comm': 'sshd', 'exe': '/usr/sbin/sshd',
                     'start_ticks': 123456, 'started': '2026-10-20T00:00:00+00:00'}
        self.title = 'sshd: developer'
        self.sockets = {'100', '101'}
        self.child = False
        self.hidden = False

    def fake_open(self, path, *args, **kwargs):
        if path == '/proc/sys/kernel/random/boot_id':
            return io.StringIO('boot-one')
        if path == '/proc/123/task/123/children':
            return io.StringIO('456' if self.child else '')
        raise FileNotFoundError(path)

    def process(self, pid):
        if pid != 123 or self.hidden:
            raise PermissionError()
        return copy.deepcopy(self.info), self.sockets, self.title

    @contextlib.contextmanager
    def proc(self):
        with contextlib.ExitStack() as stack:
            stack.enter_context(patch.object(helper.sys, 'platform', 'linux'))
            stack.enter_context(patch.object(helper.os, 'listdir', side_effect=lambda path: ['123', '456'] if path == '/proc' else ['123']))
            stack.enter_context(patch.object(helper.os, 'getuid', return_value=1000, create=True))
            stack.enter_context(patch.dict(helper.os.environ, {'SUDO_UID': '1000'}))
            stack.enter_context(patch.object(helper.os, 'pidfd_open', return_value=77, create=True))
            stack.enter_context(patch.object(helper.signal, 'pidfd_send_signal', create=True))
            stack.enter_context(patch.object(helper, 'tcp_rows', side_effect=lambda: copy.deepcopy(self.rows)))
            stack.enter_context(patch.object(helper, 'process_info', side_effect=self.process))
            stack.enter_context(patch('builtins.open', side_effect=self.fake_open))
            yield

    def inspect(self):
        with self.proc():
            return helper.inspect(17897)

    def test_reports_one_eligible_session_without_signalling(self):
        with self.proc():
            report = helper.inspect(17897)
            self.assertTrue(report['can_terminate'])
            self.assertEqual(report['processes'][0]['close_wait'], 1)
            helper.signal.pidfd_send_signal.assert_not_called()

    def test_refuses_business_process_even_if_named_sshd(self):
        self.info['exe'] = '/usr/bin/python3'
        self.assertFalse(self.inspect()['can_terminate'])

    def test_refuses_master_or_privileged_monitor(self):
        for title in ['/usr/sbin/sshd -D', 'sshd: developer [priv]']:
            self.title = title
            self.assertFalse(self.inspect()['can_terminate'])

    def test_refuses_other_user(self):
        self.info['uid'] = 1001
        self.assertFalse(self.inspect()['can_terminate'])

    def test_refuses_sessions_with_children(self):
        self.child = True
        self.assertFalse(self.inspect()['can_terminate'])

    def test_refuses_session_that_listens_on_other_ports(self):
        self.rows.append({'address': '127.0.0.1', 'port': 9000, 'inode': '102', 'state': '0A'})
        self.sockets.add('102')
        self.assertFalse(self.inspect()['can_terminate'])

    def test_refuses_when_some_listener_owners_are_hidden(self):
        self.rows.append({'address': '::1', 'port': 17897, 'inode': '999', 'state': '0A'})
        self.assertFalse(self.inspect()['can_terminate'])

    def test_empty_port_needs_no_signal(self):
        self.rows = []
        report = self.inspect()
        self.assertEqual(report['listeners'], [])
        self.assertFalse(report['can_terminate'])

    def test_refuses_pid_reuse_listener_change_and_remote_reboot(self):
        expected = self.inspect()
        for change in ['start_ticks', 'listeners', 'boot_id']:
            changed = copy.deepcopy(expected)
            if change == 'start_ticks':
                changed['identity']['processes'][0]['start_ticks'] += 1
            elif change == 'listeners':
                changed['identity']['listeners'][0]['inode'] = 'new-listener'
            else:
                changed['identity']['boot_id'] = 'another-machine'
            with self.proc(), patch.object(helper, 'inspect', return_value=changed), patch.object(helper.os, 'close'):
                with self.assertRaisesRegex(RuntimeError, '已变化'):
                    helper.terminate({'port': 17897, 'expected': expected})
                helper.signal.pidfd_send_signal.assert_not_called()

    def test_refuses_new_children_after_confirmation(self):
        expected = self.inspect()
        self.child = True
        with self.proc(), patch.object(helper.os, 'close'):
            with self.assertRaisesRegex(RuntimeError, '已变化'):
                helper.terminate({'port': 17897, 'expected': expected})
            helper.signal.pidfd_send_signal.assert_not_called()

    def test_confirmed_close_reinspects_after_opening_process_handle(self):
        expected = self.inspect()
        order = []
        with self.proc(), patch.object(helper.os, 'close') as close:
            helper.os.pidfd_open.side_effect = lambda pid: order.append(('open', pid)) or 77
            with patch.object(helper, 'inspect', side_effect=lambda port: order.append(('inspect', port)) or expected):
                helper.tcp_rows.return_value = []
                helper.tcp_rows.side_effect = lambda: []
                self.assertEqual(helper.terminate({'port': 17897, 'expected': expected}), {'released': True})
            self.assertEqual(order, [('open', 123), ('inspect', 17897)])
            helper.signal.pidfd_send_signal.assert_called_once_with(77, helper.signal.SIGTERM)
            close.assert_called_once_with(77)

    def test_inspect_request_cannot_execute_termination(self):
        output = io.StringIO()
        with self.proc(), patch.object(helper, 'terminate') as terminate, contextlib.redirect_stdout(output):
            helper.main({'operation': 'inspect', 'port': 17897})
            terminate.assert_not_called()
        self.assertTrue(json.loads(output.getvalue())['ok'])

    def test_invalid_port_is_rejected(self):
        for port in [0, -1, 65536, True, '17897; kill 1']:
            output = io.StringIO()
            with patch.object(helper, 'inspect') as inspect, contextlib.redirect_stdout(output):
                helper.main({'operation': 'inspect', 'port': port})
                inspect.assert_not_called()
            self.assertFalse(json.loads(output.getvalue())['ok'])


if __name__ == '__main__':
    unittest.main()
