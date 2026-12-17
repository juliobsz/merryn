"""M4.3 check 3. Launch the packaged desktop under private Xvfb and D-Bus."""

from contextlib import closing, contextmanager
import os
from pathlib import Path
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time

import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib


PREFIX = bytes(index % 251 for index in range(4096))
PORTAL = 'org.freedesktop.portal.Desktop'
ROOT = '/org/freedesktop/portal/desktop'
CHOOSER = 'org.freedesktop.portal.FileChooser'


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def read(project):
    return closing(sqlite3.connect(project.as_uri() + '?mode=ro', uri=True, timeout=1))


def stream(database):
    return database.execute('''
        SELECT e.id, m.id, b.id, e.state, b.completeness, b.committed_len,
               b.expected_len, b.terminal_reason FROM exchanges e
        JOIN message_revisions m ON e.id = m.exchange_id
        JOIN bodies b ON b.id = m.body_id
        WHERE e.path = '/m2.2/stream' AND m.direction = 'response'
    ''').fetchone()


def body(database, identifier):
    data = bytearray()
    for offset, chunk in database.execute(
            'SELECT offset, data FROM body_chunks WHERE body_id = ? ORDER BY offset', (identifier,)):
        require(offset == len(data), 'noncontiguous body')
        data.extend(chunk)
    return bytes(data)


@contextmanager
def running(command):
    with subprocess.Popen(command) as app:
        try:
            yield app
        finally:
            if app.poll() is None:
                app.kill()


def crash(exe, project):
    with running([exe, '--create', project, '--smoke-interrupt']) as app:
        deadline = time.monotonic() + 60
        while app.poll() is None and time.monotonic() < deadline:
            time.sleep(0.005)
            if not project.exists():
                continue
            with read(project) as database:
                if database.execute('PRAGMA user_version').fetchone()[0] != 4:
                    continue
                row = stream(database)
                if row and row[3:7] == ('active', 'in_progress', len(PREFIX), 1048576):
                    app.kill()
                    require(app.wait(timeout=10) == -signal.SIGKILL, 'writer not killed')
                    require(stream(database) == row and body(database, row[2]) == PREFIX,
                            'writer finalized or prefix changed before kill')
                    print('Killed writer:', row, flush=True)
                    return row[:3]
    raise RuntimeError('missed active committed prefix')


def evidence(project, ids, fresh=True):
    with read(project) as database:
        require(database.execute('PRAGMA integrity_check').fetchall() == [('ok',)], 'integrity')
        require(stream(database) == ids + ('interrupted', 'interrupted', len(PREFIX),
                1048576, 'writer_interrupted_on_reopen'), 'incorrect recovery state')
        require(body(database, ids[2]) == PREFIX, 'recovered prefix changed')
        require(database.execute('SELECT count(*) FROM exchanges').fetchone()[0] == 1 + fresh,
                'unexpected exchange count')
        if fresh:
            rows = database.execute('''
                SELECT m.body_id FROM exchanges e JOIN message_revisions m ON e.id = m.exchange_id
                WHERE e.method = 'POST' AND e.status_code = 201 AND e.state = 'complete'
                  AND m.direction = 'response'
            ''').fetchall()
            require(len(rows) == 1 and body(database, rows[0][0]) == bytes(range(256)),
                    'fresh capture missing or changed')
        return {table: database.execute(f'SELECT * FROM {table} ORDER BY 1, 2').fetchall()
                for table in ('connections', 'exchanges', 'message_revisions', 'message_headers',
                              'bodies', 'body_chunks', 'exchange_annotations')}


class Picker(dbus.service.Object):
    """Answer only the three path prompts; the packaged desktop performs all file operations."""

    def __init__(self, bus, backup, restored):
        super().__init__(dbus.service.BusName(PORTAL, bus, do_not_queue=True), ROOT)
        self.choices = [('save', backup), ('open', backup), ('save', restored)]

    def choose(self, operation, sender, options):
        expected, destination = self.choices.pop(0)
        require(operation == expected, 'unexpected picker')
        owner = sender[1:].replace('.', '_')
        path = f"{ROOT}/request/{owner}/{options['handle_token']}"
        message = dbus.lowlevel.SignalMessage(path, 'org.freedesktop.portal.Request', 'Response')
        message.set_destination(sender)
        message.append(0, {'uris': [destination.as_uri()]}, signature='ua{sv}')

        def respond():
            self.connection.send_message(message)
            return GLib.SOURCE_REMOVE

        GLib.idle_add(respond)
        return path

    @dbus.service.method(CHOOSER, 'ssa{sv}', 'o', sender_keyword='sender')
    def SaveFile(self, parent, title, options, sender=None):
        return self.choose('save', sender, options)

    @dbus.service.method(CHOOSER, 'ssa{sv}', 'o', sender_keyword='sender')
    def OpenFile(self, parent, title, options, sender=None):
        return self.choose('open', sender, options)


def snapshot(exe, project, backup, restored):
    DBusGMainLoop(set_as_default=True)
    picker = Picker(dbus.SessionBus(), backup, restored)
    with running([exe, '--open', project]) as app:
        window = subprocess.check_output(['xdotool', 'search', '--sync', '--onlyvisible',
                                          '--pid', str(app.pid)], timeout=45).splitlines()[0]
        subprocess.run(['xdotool', 'windowfocus', window], check=True)
        for shortcut, destination in [('ctrl+shift+b', backup), ('ctrl+shift+r', restored)]:
            time.sleep(1)
            subprocess.run(['xdotool', 'key', shortcut], check=True)
            deadline = time.monotonic() + 30
            while not destination.exists():
                require(app.poll() is None and time.monotonic() < deadline,
                        f'{shortcut} failed: {picker.choices}')
                GLib.MainContext.default().iteration(False)
                time.sleep(0.01)
        require(not picker.choices and app.poll() is None, 'incomplete live restore')


def check(exe, folder):
    project, backup, restored = [folder / f'{name}.wbproj' for name in ('live', 'backup', 'copy')]
    ids = crash(exe, project)
    subprocess.run([exe, '--open', project, '--smoke-launch'], check=True, timeout=90)
    evidence(project, ids, fresh=False)
    subprocess.run([exe, '--open', project, '--smoke-capture'], check=True, timeout=90)
    expected = evidence(project, ids)
    snapshot(exe, project, backup, restored)
    subprocess.run([exe, '--open', restored, '--smoke-launch'], check=True, timeout=90)
    for path in (project, backup, restored):
        require(evidence(path, ids) == expected, f'evidence changed in {path.name}')
    print('Recovery, fresh capture, live backup and restore passed:',
          {table: len(rows) for table, rows in expected.items()})


if __name__ == '__main__':
    if len(sys.argv) == 2:
        os.environ.pop('WAYLAND_DISPLAY', None)
        os.execvp('xvfb-run', ['xvfb-run', '-a', 'dbus-run-session', '--', sys.executable,
                               __file__, sys.argv[1], '--isolated'])
    require(len(sys.argv) == 3 and sys.argv[2] == '--isolated',
            'usage: recovery_check.py /path/to/packaged/workbench-desktop')
    with tempfile.TemporaryDirectory() as directory:
        os.environ['HOME'] = directory
        check(Path(sys.argv[1]).resolve(), Path(directory))
