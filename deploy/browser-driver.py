"""Persistent, guest-local CDP driver. Attaches to an existing browser only.

The JSONL wire protocol is Kindred-owned. No API authentication or model calls.
Uses the standard library so existing guests need no new Python dependencies.
"""
import base64
import hashlib
import json
import os
import shlex
import subprocess
from pathlib import Path
import secrets
import socket
import struct
import sys
import time
from urllib.parse import urlsplit

LIMIT = 8 * 1024 * 1024

# Only these Kindred-owned messages cross the wire. Never forward arbitrary CDP
# exception descriptions, page contents, URLs, credentials or supplied values.
ERRORS = {
    'not_focused': 'No focused tab at the requested origin. A native dialog, browser chrome or another tab may need ordinary computer tools.',
    'navigation': 'The browser is still navigating or its page context changed. Inspect the current page before continuing.',
    'authentication': 'Sign-in or verification requires the normal human-interaction flow; no page observation was sent to Decisions.',
    'unsupported_frame': 'A visible embedded frame needs ordinary computer tools; no page observation was sent to Decisions.',
    'origin_changed': 'The page left the requested origin. Inspect the current page before choosing another origin.',
    'identity_changed': 'The selected browser profile, process or display changed; no further input was attempted.',
    'endpoint_unavailable': 'This browser profile has no usable observation connection. Open it with Kindred computer tools.',
    'unavailable': 'Existing browser connection or observation unavailable',
}


class BrowserUnavailable(RuntimeError):
    def __init__(self, code):
        self.code = code if code in ERRORS else 'unavailable'
        super().__init__(ERRORS[self.code])


def wire_error(error):
    code = error.code if isinstance(error, BrowserUnavailable) else 'unavailable'
    return {'error': ERRORS[code], 'code': code}


class WebSocket:
    def __init__(self, url):
        parts = urlsplit(url)
        if parts.scheme != 'ws' or parts.hostname != '127.0.0.1' or not parts.port or parts.username or parts.password:
            raise ValueError('Only guest-loopback browser sockets are supported')
        self.socket = socket.create_connection(('127.0.0.1', parts.port), timeout=10)
        self.socket.settimeout(10)
        nonce = base64.b64encode(secrets.token_bytes(16)).decode()
        request = (f'GET {parts.path} HTTP/1.1\r\nHost: 127.0.0.1:{parts.port}\r\nUpgrade: websocket\r\n'
                   f'Connection: Upgrade\r\nSec-WebSocket-Key: {nonce}\r\nSec-WebSocket-Version: 13\r\n\r\n')
        self.socket.sendall(request.encode())
        header = bytearray()
        while not header.endswith(b'\r\n\r\n'):
            header.extend(self.read(1))
            if len(header) > 16384:
                raise ValueError('Browser handshake too large')
        expected = base64.b64encode(hashlib.sha1((nonce + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').encode()).digest()).decode()
        headers = dict(line.split(':', 1) for line in header.decode().split('\r\n')[1:] if ':' in line)
        if header.split(b'\r\n')[0] != b'HTTP/1.1 101 WebSocket Protocol Handshake' and not header.startswith(b'HTTP/1.1 101 '):
            raise ValueError('Browser rejected WebSocket handshake')
        if {k.lower(): v.strip() for k, v in headers.items()}.get('sec-websocket-accept') != expected:
            raise ValueError('Invalid browser WebSocket handshake')

    def read(self, count):
        result = bytearray()
        while len(result) < count:
            chunk = self.socket.recv(count - len(result))
            if not chunk:
                raise EOFError('Browser disconnected')
            result.extend(chunk)
        return bytes(result)

    def send(self, payload, opcode=1):
        mask = secrets.token_bytes(4)
        size = len(payload)
        if size > LIMIT:
            raise ValueError('Browser message too large')
        prefix = bytes([0x80 | opcode])
        if size < 126:
            prefix += bytes([0x80 | size])
        elif size < 65536:
            prefix += bytes([0x80 | 126]) + struct.pack('!H', size)
        else:
            prefix += bytes([0x80 | 127]) + struct.pack('!Q', size)
        self.socket.sendall(prefix + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))

    def receive(self):
        result = bytearray()
        started = False
        while True:
            first, second = self.read(2)
            opcode, finished = first & 15, bool(first & 0x80)
            if first & 0x70 or second & 0x80:
                raise ValueError('Unsupported browser frame')
            size = second & 127
            if size == 126:
                size = struct.unpack('!H', self.read(2))[0]
            elif size == 127:
                size = struct.unpack('!Q', self.read(8))[0]
            if len(result) + size > LIMIT:
                raise ValueError('Browser message too large')
            payload = self.read(size)
            if opcode == 8:
                raise EOFError('Browser closed connection')
            if opcode in (9, 10):
                if not finished or size > 125:
                    raise ValueError('Invalid control frame')
                if opcode == 9:
                    self.send(payload, 10)
                continue
            if opcode not in (0, 1) or (opcode == 0) != started:
                raise ValueError('Invalid browser text frame')
            started = True
            result.extend(payload)
            if finished:
                return json.loads(result)


def bound_browser(profile, display, port):
    profile = Path(profile)
    if profile.is_symlink() or str(profile.resolve()) != str(profile):
        raise ValueError('Browser profile must be exact and unlinked')
    matches = []
    for entry in Path('/proc').iterdir():
        if not entry.name.isdecimal():
            continue
        try:
            args = [a for a in (entry / 'cmdline').read_bytes().split(b'\0') if a]
            if len(args) == 1:
                args = [a.encode() for a in shlex.split(args[0].decode())]
            env = (entry / 'environ').read_bytes().split(b'\0')
            if not (args and [a for a in args if a.startswith(b'--user-data-dir=')] == [f'--user-data-dir={profile}'.encode()]
                    and not any(a.startswith((b'--type=', b'--app=')) for a in args)
                    and os.path.abspath(os.fsdecode(args[0])) == os.path.abspath(os.readlink(entry / 'exe'))
                    and Path(os.readlink(entry / 'exe')).name in ('chrome', 'chromium', 'chromium-browser')
                    and entry.stat().st_uid == os.getuid()):
                continue
            if display:
                if [e for e in env if e.startswith(b'DISPLAY=')] not in ([], [f'DISPLAY={display}'.encode()]):
                    continue
                # Chromium may clear its environment. Require a native window
                # for this exact parent on the server-selected X11 display.
                windows = subprocess.run(['xdotool', 'search', '--onlyvisible', '--pid', entry.name],
                    env={**os.environ, 'DISPLAY':display}, capture_output=True, timeout=3)
                if windows.returncode or not windows.stdout.strip():
                    continue
            inodes = set()
            for line in (entry / 'net/tcp').read_text().splitlines()[1:]:
                fields = line.split()
                if fields[1] == f'0100007F:{port:04X}' and fields[3] == '0A':
                    inodes.add(fields[9])
            sockets = {f'socket:[{inode}]' for inode in inodes}
            for fd in (entry / 'fd').iterdir():
                try:
                    if os.readlink(fd) in sockets:
                        break
                except FileNotFoundError:
                    # A navigating tab can close unrelated descriptors mid-walk.
                    continue
            else:
                continue
            matches.append((int(entry.name), (entry / 'stat').read_text().split(') ',1)[1].split()[19]))
        except (OSError, ValueError, subprocess.SubprocessError):
            continue
    if len(matches) != 1:
        raise ValueError('Browser endpoint does not match the selected profile/process/display')
    return matches[0]


class Driver:
    def __init__(self, profile, observer, display=None):
        try:
            lines = (Path(profile) / 'DevToolsActivePort').read_text().splitlines()
        except OSError:
            raise BrowserUnavailable('endpoint_unavailable') from None
        if len(lines) != 2 or not lines[0].isdigit() or not lines[1].startswith('/devtools/browser/'):
            raise ValueError('No supported debugging connection for this browser profile')
        port = int(lines[0])
        if not 1 <= port <= 65535:
            raise ValueError('Invalid browser port')
        self.profile, self.display, self.port, self.endpoint_lines = str(profile), display, port, lines
        self.binding = bound_browser(self.profile, display, port)
        self.ws = WebSocket(f'ws://127.0.0.1:{port}{lines[1]}')
        self.next_id = 0
        self.session = None
        self.context = None
        self.observer = observer
        self.snapshot = None
        self.origin = None

    def call(self, method, params=None, session=None):
        self.next_id += 1
        request_id = self.next_id
        request = {'id': request_id, 'method': method, 'params': params or {}}
        if session:
            request['sessionId'] = session
        self.ws.send(json.dumps(request).encode())
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            response = self.ws.receive()
            if response.get('id') != request_id:
                continue
            if 'error' in response:
                raise BrowserUnavailable('navigation')
            return response['result']
        raise TimeoutError('Browser protocol timed out')

    def evaluate(self, expression, context=None, session=None):
        params = {'expression': expression, 'returnByValue': True, 'awaitPromise': True}
        if context is not None:
            params['contextId'] = context
        result = self.call('Runtime.evaluate', params, session or self.session)
        if result.get('exceptionDetails'):
            description = result['exceptionDetails'].get('exception', {}).get('description', '')
            for code in ERRORS:
                if description.splitlines()[0:1] == ['Error: kindred:' + code]:
                    raise BrowserUnavailable(code)
            raise BrowserUnavailable('navigation')
        return result['result'].get('value')

    def binding_current(self):
        return (Path(self.profile, 'DevToolsActivePort').read_text().splitlines() == self.endpoint_lines
                and bound_browser(self.profile, self.display, self.port) == self.binding)

    def observe(self, origin, values):
        # Reading a page immediately after open/click used to fail during normal
        # navigation. Retry observations only, never a dispatched action.
        deadline = time.monotonic() + 2
        while True:
            try:
                return self.observe_once(origin, values)
            except BrowserUnavailable as error:
                if error.code not in ('navigation', 'not_focused') or time.monotonic() >= deadline:
                    raise
                time.sleep(0.1)

    def focus_page(self, origin=None):
        self.snapshot = None
        if not self.binding_current():
            raise BrowserUnavailable('identity_changed')
        # Identify the focused visible tab from this browser profile. Never
        # switch tabs or select another bot's browser to obtain an observation.
        tabs = self.call('Target.getTargets')['targetInfos']
        visible = []
        for tab in tabs:
            prefix = origin + '/' if origin else 'https://'
            if tab['type'] != 'page' or not tab['url'].startswith(prefix):
                continue
            session, keep = None, False
            try:
                session = self.call('Target.attachToTarget', {'targetId': tab['targetId'], 'flatten': True})['sessionId']
                self.call('Page.enable', session=session)
                self.call('Runtime.enable', session=session)
                frame = self.call('Page.getFrameTree', session=session)['frameTree']['frame']['id']
                context = self.call('Page.createIsolatedWorld', {'frameId': frame, 'worldName': 'kindred-browser-worker' if origin else 'kindred-private-login'}, session)['executionContextId']
                if self.evaluate('document.visibilityState === "visible" && document.hasFocus()', context, session):
                    visible.append((session, context))
                    keep = True
            except BrowserUnavailable:
                # An inactive tab navigating must not block the focused tab.
                pass
            finally:
                if session and not keep:
                    try:
                        self.call('Target.detachFromTarget', {'sessionId': session})
                    except Exception:
                        pass
        if len(visible) != 1:
            for session, _ in visible:
                self.call('Target.detachFromTarget', {'sessionId': session})
            raise BrowserUnavailable('not_focused')
        if self.session:
            try:
                self.call('Target.detachFromTarget', {'sessionId': self.session})
            except Exception:
                pass
        self.session, self.context = visible[0]

    def website_login(self, source, request):
        # The public browser worker cannot request this operation. Only the
        # separate owner handler opens a login driver with this script.
        if request['op'] != 'login_inspect':
            return self.login_once(source, request)
        return self.inspect_login(source, wait=request.get('wait', True))

    def inspect_login(self, source, wait=True, expected_page=None):
        # Keep card checks short. After the identifier, allow more time for
        # same-tab navigation and hydration. Only the inspection can repeat.
        deadline = time.monotonic() + (12 if expected_page else 3)
        if expected_page:
            time.sleep(0.15)
        while True:
            try:
                result = self.login_once(source, {'op': 'login_inspect',
                    'icon': wait and expected_page is None}, expected_page)
            except BrowserUnavailable as error:
                if error.code not in ('navigation', 'not_focused'):
                    raise
                result = {'reason': error.code}
            pending = result.get('reason') in ('navigation', 'not_focused', 'no_password', 'identifier', 'loading')
            if expected_page and result.get('step') == 'identifier':
                pending = True
            if not wait or not pending or time.monotonic() >= deadline:
                return result
            time.sleep(0.15)

    def password_step(self, source, frame, origin):
        # Only the next page in the owner's original tab and website may
        # continue this approval. Never replay the identifier or a password.
        result = self.inspect_login(source, expected_page=(frame, origin))
        if (result.get('origin') != origin or result.get('step') == 'identifier'
                or result.get('reason') == 'identifier'):
            raise BrowserUnavailable('authentication')
        return result

    def login_once(self, source, request, expected_page=None):
        self.focus_page()
        frame = self.call('Page.getFrameTree', session=self.session)['frameTree']['frame']

        if expected_page and expected_page != (frame['id'], frame['securityOrigin']):
            raise BrowserUnavailable('origin_changed')

        # Bind both calls to the isolated world's Document object. A navigation
        # destroys that handle even if a new context reuses a numeric id.
        handle = self.call('Runtime.evaluate', {
            'expression': 'document', 'contextId': self.context
        }, self.session)
        document = handle.get('result', {}).get('objectId')
        if 'exceptionDetails' in handle or not document:
            raise BrowserUnavailable('navigation')

        def invoke(signature=None, login=None):
            result = self.call('Runtime.callFunctionOn', {
                'functionDeclaration': source, 'objectId': document,
                'arguments': [{'value': signature}, {'value': login}],
                'returnByValue': True, 'silent': True, 'awaitPromise': True
            }, self.session)
            if 'exceptionDetails' in result:
                raise BrowserUnavailable('navigation')
            return result['result'].get('value')

        signature = invoke()
        if not self.binding_current():
            raise BrowserUnavailable('identity_changed')
        if isinstance(signature, str) and request['op'] == 'login_inspect':
            # Diagnostics are a closed set. No page text, paths or field values.
            # Naming the site lets its owner save a login for a page that needs manual control.
            if signature in ('loading', 'not_focused', 'no_password', 'identifier', 'verification',
                             'embedded', 'multiple', 'filled', 'unsupported', 'new_password'):
                return {'reason': signature, 'origin': frame['securityOrigin']}
        if (not isinstance(signature, list) or len(signature) < 3
                or signature[2] not in ('identifier', 'form', 'docmost')
                or signature[0] != frame['securityOrigin'] or type(signature[1]) is not bool):
            raise BrowserUnavailable('authentication')
        # Tie approval to this exact process, tab, document and login form.
        # Paths (which can contain private data) never leave the guest.
        binding = [self.binding, frame['id'], frame['loaderId'], signature]
        stamp = hashlib.sha256(json.dumps(binding).encode()).hexdigest()
        if request['op'] == 'login_inspect':
            receipt = {'origin': signature[0], 'username': signature[1], 'stamp': stamp}
            if signature[2] != 'form':
                receipt['step'] = signature[2]
            if request.get('icon'):
                icon = invoke('site-icon')
                if isinstance(icon, str) and len(icon) <= 12000 and icon.startswith('data:image/png;base64,'):
                    receipt['icon'] = icon
            return receipt
        if request.get('origin') != signature[0] or request.get('stamp') != stamp:
            raise BrowserUnavailable('navigation')
        if request['op'] == 'login_identifier':
            if signature[2] != 'identifier' or not request.get('username'):
                raise BrowserUnavailable('authentication')
            try:
                if not invoke(signature, {'username': request['username']}):
                    raise BrowserUnavailable('authentication')
            except BrowserUnavailable as error:
                # Leaving the page is this step's usual result. Only the next
                # password form on this website can continue the approval.
                if error.code != 'navigation':
                    raise
            return self.password_step(source, frame['id'], signature[0])
        if signature[2] == 'identifier':
            raise BrowserUnavailable('authentication')
        if signature[2] == 'docmost':
            submitted = invoke(signature, request['login'])
            if submitted in ('verification', 'declined'):
                return {'submitted': False, 'reason': submitted}
            return {'submitted': submitted is True}
        try:
            before = invoke(signature, request['login'])
            if not before:
                return {'submitted': False}
        except BrowserUnavailable as error:
            if error.code != 'navigation':
                raise
            before = None
        return self.login_outcome(source, signature[0], before)

    def login_outcome(self, source, origin, before):
        # Watch the page until it settles. Never send the login again. A form
        # that stays or comes back means the website did not accept it.
        settle = {'gone': 1.5, 'verification': .5, 'declined': .7, 'empty': 3, 'restarted': 3}
        deadline, state, since = time.monotonic() + 15, None, 0
        while time.monotonic() < deadline:
            time.sleep(0.2)
            try:
                self.focus_page()
                latest = self.page_function(source, {'op': 'outcome', 'before': before})
            except BrowserUnavailable as error:
                if error.code == 'identity_changed':
                    raise
                latest = 'pending'
            if latest != state:
                state, since = latest, time.monotonic()
            if state in settle and time.monotonic() - since >= settle[state]:
                break
        else:
            state = None
        if state == 'gone':
            return {'submitted': True}
        # The page keeps no login the bot could later reveal.
        try:
            self.focus_page()
            self.page_function(source, {'op': 'clear'})
        except BrowserUnavailable:
            pass
        if state == 'verification':
            return {'submitted': False, 'reason': 'verification'}
        if state is None:
            return {'submitted': False}
        reply = {'submitted': False, 'reason': 'declined'}
        try:
            page = self.login_once(source, {'op': 'login_inspect'})
            if page.get('origin') == origin and 'stamp' in page and 'step' not in page:
                reply['page'] = page
        except BrowserUnavailable:
            pass
        return reply

    def page_function(self, source, *arguments):
        handle = self.call('Runtime.evaluate', {
            'expression': 'document', 'contextId': self.context
        }, self.session)
        document = handle.get('result', {}).get('objectId')
        if 'exceptionDetails' in handle or not document:
            raise BrowserUnavailable('navigation')
        result = self.call('Runtime.callFunctionOn', {
            'functionDeclaration': source, 'objectId': document,
            'arguments': [{'value': value} for value in arguments],
            'returnByValue': True, 'silent': True, 'awaitPromise': True
        }, self.session)
        if 'exceptionDetails' in result:
            raise BrowserUnavailable('navigation')
        return result['result'].get('value')

    def observe_once(self, origin, values):
        self.focus_page(origin)
        self.origin = origin
        self.evaluate('globalThis.kindredBrowser = ' + self.observer, self.context)
        result = self.evaluate('kindredBrowser.observe(' + json.dumps(values) + ',' + json.dumps(secrets.token_hex(24)) + ')', self.context)
        capture_check = 'kindredBrowser.captureStatus(' + json.dumps(origin) + ')'
        status = self.evaluate(capture_check, self.context)
        if status != 'ready':
            raise BrowserUnavailable(status)
        image = self.call('Page.captureScreenshot', {'format': 'png', 'captureBeyondViewport': False}, self.session)['data']
        status = self.evaluate(capture_check, self.context)
        if status != 'ready':
            raise BrowserUnavailable(status)
        if not self.binding_current():
            raise BrowserUnavailable('identity_changed')
        result['image'] = 'data:image/png;base64,' + image
        self.snapshot = result['snapshot_id']
        return result

    def act(self, snapshot, choice):
        dispatched = False
        if not self.snapshot or snapshot != self.snapshot:
            return {'applied': False, 'uncertain': False, 'detail': 'Stale browser snapshot; no action attempted'}
        args = json.dumps(snapshot) + ',' + json.dumps(choice)
        try:
            if not self.binding_current():
                return {'applied': False, 'uncertain': False, 'detail': 'Browser identity changed; no action attempted'}
            if not self.evaluate('document.hasFocus() && document.visibilityState === "visible"', self.context):
                return {'applied': False, 'uncertain': False, 'detail': 'Browser tab lost focus; no action attempted'}
            action = self.evaluate('kindredBrowser.prepare(' + args + ')', self.context)
            if 'rejected' in action:
                return {'applied': False, 'uncertain': False, 'detail': action['rejected']}
            kind = action['kind']
            dispatched = True
            if kind in ('click', 'check', 'fill'):
                for event in ('mousePressed', 'mouseReleased'):
                    self.call('Input.dispatchMouseEvent', {'type': event, 'x': action['x'], 'y': action['y'], 'button': 'left', 'clickCount': 1}, self.session)
                if kind == 'fill':
                    value = self.evaluate('kindredBrowser.fill(' + args + ')', self.context)
                    self.call('Input.insertText', {'text': value}, self.session)
            elif kind == 'select':
                self.evaluate('kindredBrowser.select(' + args + ')', self.context)
            elif kind == 'scroll':
                self.call('Input.dispatchMouseEvent', {'type': 'mouseWheel', 'x': 100, 'y': 100, 'deltaX': 0, 'deltaY': action['amount']}, self.session)
            elif kind == 'wait':
                time.sleep(0.25)
            else:
                raise RuntimeError('Unsupported action')
            if kind in ('check', 'fill', 'select') and not self.evaluate('kindredBrowser.verify(' + args + ')', self.context):
                raise RuntimeError('Field or checkbox verification failed')
            return {'applied': True, 'uncertain': False, 'detail': 'Input dispatched; field state verified' if kind in ('check', 'fill', 'select') else 'Input dispatched; inspect the next observation'}
        except Exception:
            return {'applied': False, 'uncertain': dispatched, 'detail': 'Action may have changed the page; inspect current state before continuing' if dispatched else 'Page changed or browser unavailable; no action attempted'}
        finally:
            # A choice can be used only once, including failed dispatch attempts.
            self.snapshot = None


def serve(profile, display=None):
    driver = None
    login = False
    for line in iter(lambda: sys.stdin.buffer.readline(65537), b''):
        try:
            if len(line) > 65536 or not line.endswith(b'\n'):
                raise ValueError('Browser request exceeds its limit')
            request = json.loads(line)
            if request['op'] == 'hello':
                if driver or request['protocol'] != 1 or not isinstance(request['observer'], str) or len(request['observer']) > 32000:
                    raise ValueError('Invalid browser handshake')
                driver = Driver(profile, request['observer'], display)
                login = request.get('login') is True
                response = {'protocol': 1}
            elif driver and request['op'] in ('login_inspect', 'login_identifier', 'login_submit') and login:
                response = driver.website_login(driver.observer, request)
            elif driver and not login and request['op'] == 'observe':
                response = driver.observe(request['origin'], request['values'])
            elif driver and not login and request['op'] == 'act':
                response = driver.act(request['snapshot_id'], request['choice_id'])
            else:
                raise ValueError('Unsupported browser request')
        except Exception as error:
            # Never include page HTML, supplied text, credentials or protocol
            # response bodies in an error. Runtime records action uncertainty.
            response = wire_error(error)
        data = json.dumps(response, ensure_ascii=False).encode()
        if len(data) > LIMIT:
            data = b'{"error":"Browser response exceeds its limit"}'
        sys.stdout.buffer.write(data + b'\n')
        sys.stdout.buffer.flush()


if __name__ == '__main__':
    serve(sys.argv[1], sys.argv[2] if len(sys.argv) > 2 else None)
