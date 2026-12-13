"""Exercise the real browser driver on an isolated local assessment form.

Usage: python3 tools/test-browser-worker.py --chrome /path/to/chrome --playwright-module /path/to/playwright
The developer fixture uses an installed Node/Playwright browser launcher. The
guest driver under test still uses only Python's standard library and CDP.
No account, VM, scan, external website or Decisions model is used.
"""
import argparse
import importlib.util
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import queue
import subprocess
import tempfile
import threading
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('browser_driver', ROOT / 'deploy/browser-driver.py')
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

PAGE = b'''<!doctype html><title>Local assessment fixture</title>
<label><input id="safe" type="checkbox">Safe checks</label>
<label><input id="other" type="checkbox" checked>Preserve this setting</label>
<label>Targets<textarea id="targets">old target</textarea></label>
<label>Policy<select id="policy"><option value="basic">Basic</option><option value="advanced">Advanced</option></select></label>
<label hidden>Password<input type="password" id="secret" value="private-fixture"></label>
<label hidden>Code<input autocomplete="one-time-code" value="654321"></label>
<button id="save" onclick="document.getElementById('result').textContent='Saved locally'">Save configuration</button><p id="result"></p>
<button disabled>Disabled action</button><input hidden value="hidden-fixture">
<script>document.getElementById('targets').addEventListener('input',()=>window.inputReceived=true)</script>'''

BOOTSTRAP = '''const {chromium} = require(process.argv[1]);
(async () => {
  const context = await chromium.launchPersistentContext(process.argv[2], {
    executablePath: process.argv[3], headless: !process.env.KINDRED_BROWSER_FIXTURE_DISPLAY, timeout: 10000,
    args: ['--remote-debugging-address=127.0.0.1', '--remote-debugging-port=0', '--ozone-platform=x11']
  });
  const stop = async () => { await context.close(); process.exit(0); };
  process.once('SIGTERM', stop);
  process.once('SIGINT', stop);
  process.stdin.resume();
  process.stdin.once('end', stop);
  await context.route('https://login.example.test/**', route=>{
    const request=route.request();
    if (request.url()==='https://login.example.test/session') {
      const data=new URLSearchParams(request.postData());
      const ok=request.method()==='POST'&&data.get('pass')==='synthetic-only'&&
        data.get('account')==='test@example.test'&&data.get('empty')==='true'&&
        data.get('action')==='login'&&data.get('formValue')==='preserved';
      return route.fulfill({contentType:'text/html',body:'<body data-correct="'+ok+'">Result</body>'});
    }
    return route.fulfill({
      contentType:'text/html',
      body:`<!doctype html><form method="post" action="/session">
        <input type="email" name="account" required><input type="password" name="pass" required>
        <input type="hidden" name="formValue" value="preserved"><input type="hidden" name="empty">
        <button name="action" value="login">Sign in</button></form>
        <script>document.forms[0].onsubmit=e=>{
          e.target.elements.empty.value=String(e.target.elements.pass.value==='');
        }</script>`
    });
  });
  await context.pages()[0].goto(process.argv[4], {timeout: 10000});
  // Wait for the actual compositor surface, not only DOM navigation.
  let surface=false;
  for(let attempt=0;attempt<40;attempt++){
    try{await context.pages()[0].screenshot({timeout:1000});surface=true;break;}
    catch(error){console.error('Fixture compositor not ready: '+error.message);await new Promise(resolve=>setTimeout(resolve,50));}
  }
  if(!surface)throw Error('Fixture compositor did not become ready');
  console.log('ready');
})().catch(error => { console.error(error.message); process.exitCode = 1; });'''


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header('Content-Type', 'text/html; charset=utf-8')
        self.end_headers()
        self.wfile.write(PAGE)

    def log_message(self, *args):
        pass


class BrowserTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.directory = tempfile.TemporaryDirectory(prefix='kindred-browser-worker-')
        cls.addClassCleanup(cls.directory.cleanup)
        cls.server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        cls.addClassCleanup(cls.server.server_close)
        cls.addClassCleanup(cls.server.shutdown)
        threading.Thread(target=cls.server.serve_forever, daemon=True).start()
        cls.origin = f'http://127.0.0.1:{cls.server.server_port}'
        # Prepare an already-loaded browser, the driver's production entry
        # condition after normal computer tools open the site.
        cls.browser = subprocess.Popen([NODE, '-e', BOOTSTRAP, PLAYWRIGHT_MODULE,
            cls.directory.name, CHROME, cls.origin + '/settings'], stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, text=True)
        cls.addClassCleanup(cls.stop_browser)
        ready = queue.Queue()
        threading.Thread(target=lambda: ready.put(cls.browser.stdout.readline()), daemon=True).start()
        if ready.get(timeout=25).strip() != 'ready':
            raise RuntimeError('Isolated Chromium did not start')
        cls.driver = module.Driver(cls.directory.name, (ROOT / 'deploy/browser-observer.js').read_text(), __import__('os').environ.get('KINDRED_BROWSER_FIXTURE_DISPLAY'))
        cls.addClassCleanup(cls.driver.ws.socket.close)
        observation = cls.driver.observe(cls.origin, {})
        if 'Safe checks' not in observation['text']:
            raise RuntimeError('Fixture tab did not become observable')

    @classmethod
    def stop_browser(cls):
        cls.browser.terminate()
        try:
            cls.browser.wait(timeout=5)
        except subprocess.TimeoutExpired:
            cls.browser.kill()
            cls.browser.wait()
        cls.browser.stdin.close()
        cls.browser.stdout.close()

    def setUp(self):
        self.driver.call('Page.navigate', {'url': self.origin + '/settings'}, self.driver.session)
        deadline = time.monotonic() + 5
        while True:
            try:
                observation = self.driver.observe(self.origin, {})
                if 'Safe checks' in observation['text']:
                    break
            except Exception:
                pass
            if time.monotonic() > deadline:
                raise RuntimeError('Fixture did not reload')
            time.sleep(0.05)

    def action(self, observation, label):
        choice = next(c for c in observation['candidates'] if label in c['label'])
        return self.driver.act(observation['snapshot_id'], choice['id'])

    def test_precise_settings_and_exact_multiline_target_list(self):
        targets = '192.0.2.1\n198.51.100.0/24\nexample.test\n\u00e9valuation.test'
        observation = self.driver.observe(self.origin, {'targets': targets})
        self.assertTrue(observation['image'].startswith('data:image/png;base64,'))
        self.assertNotIn('private-fixture', json.dumps(observation))
        self.assertNotIn('654321', json.dumps(observation))
        self.assertNotIn('hidden-fixture', json.dumps(observation))
        self.assertFalse(any('Disabled action' in c['label'] for c in observation['candidates']))
        self.assertTrue(self.action(observation, 'Set checkbox \u201cSafe checks\u201d to checked')['applied'])
        observation = self.driver.observe(self.origin, {'targets': targets})
        self.assertTrue(self.action(observation, 'Fill \u201cTargets\u201d')['applied'])
        self.assertEqual(self.driver.evaluate('document.getElementById("targets").value'), targets)
        self.assertTrue(self.driver.evaluate('window.inputReceived'))
        observation = self.driver.observe(self.origin, {})
        self.assertTrue(self.action(observation, 'to \u201cAdvanced\u201d')['applied'])
        self.assertEqual(self.driver.evaluate('document.getElementById("policy").value'), 'advanced')
        self.assertTrue(self.driver.evaluate('document.getElementById("other").checked'))
        observation = self.driver.observe(self.origin, {})
        self.assertTrue(self.action(observation, 'Click \u201cSave configuration\u201d')['applied'])
        self.assertEqual(self.driver.evaluate('document.getElementById("result").textContent'), 'Saved locally')

    def test_copied_endpoint_foreign_profile_cannot_connect_or_mutate(self):
        before = self.driver.evaluate('document.getElementById("safe").checked')
        with tempfile.TemporaryDirectory(prefix='kindred-foreign-profile-') as other:
            Path(other, 'DevToolsActivePort').write_bytes(Path(self.directory.name, 'DevToolsActivePort').read_bytes())
            with self.assertRaises(ValueError):
                module.Driver(other, (ROOT / 'deploy/browser-observer.js').read_text())
        self.assertEqual(self.driver.evaluate('document.getElementById("safe").checked'), before)

    def test_endpoint_swap_after_observation_refuses_before_input(self):
        observation = self.driver.observe(self.origin, {})
        path = Path(self.directory.name) / 'DevToolsActivePort'
        original = path.read_bytes()
        try:
            path.write_text('1\n/devtools/browser/foreign\n')
            receipt=self.action(observation, 'Set checkbox \u201cSafe checks\u201d')
            self.assertFalse(receipt['applied'])
            self.assertFalse(receipt['uncertain'])
            self.assertFalse(self.driver.evaluate('document.getElementById("safe").checked'))
        finally:
            path.write_bytes(original)
        display=__import__('os').environ.get('KINDRED_BROWSER_FIXTURE_DISPLAY')
        if display:
            with self.assertRaises(ValueError):
                module.Driver(self.directory.name, (ROOT / 'deploy/browser-observer.js').read_text(), ':65530')

    def test_stale_page_and_replayed_choices_are_rejected(self):
        observation = self.driver.observe(self.origin, {})
        self.driver.evaluate('document.getElementById("safe").disabled=true')
        receipt = self.action(observation, 'Set checkbox \u201cSafe checks\u201d')
        self.assertFalse(receipt['applied'])
        self.assertFalse(receipt['uncertain'])
        self.assertFalse(self.driver.evaluate('document.getElementById("safe").checked'))
        self.driver.evaluate('document.getElementById("safe").disabled=false')
        observation = self.driver.observe(self.origin, {})
        self.assertTrue(self.action(observation, 'Set checkbox \u201cSafe checks\u201d')['applied'])
        receipt = self.action(observation, 'Set checkbox \u201cSafe checks\u201d')
        self.assertFalse(receipt['applied'])
        self.assertTrue(self.driver.evaluate('document.getElementById("safe").checked'))

    def test_covered_elements_and_frames_require_fallback(self):
        observation = self.driver.observe(self.origin, {})
        self.driver.evaluate('document.body.insertAdjacentHTML("beforeend", `<div style="position:fixed;inset:0;z-index:9999"></div>`)')
        receipt = self.action(observation, 'Set checkbox \u201cSafe checks\u201d')
        self.assertFalse(receipt['applied'])
        self.assertFalse(self.driver.evaluate('document.getElementById("safe").checked'))
        self.driver.evaluate('document.body.insertAdjacentHTML("beforeend", `<iframe src="about:blank"></iframe>`)')
        with self.assertRaises(RuntimeError):
            self.driver.observe(self.origin, {})

    def test_worker_wire_protocol_and_unavailable_profile(self):
        request = json.dumps({'op': 'hello', 'protocol': 1, 'observer': (ROOT / 'deploy/browser-observer.js').read_text()}) + '\n'
        result = subprocess.run(['python3', str(ROOT / 'deploy/browser-driver.py'), self.directory.name], input=request,
            text=True, capture_output=True, timeout=15, check=True)
        self.assertEqual(json.loads(result.stdout), {'protocol': 1})
        with tempfile.TemporaryDirectory() as absent:
            result = subprocess.run(['python3', str(ROOT / 'deploy/browser-driver.py'), absent], input=request,
                text=True, capture_output=True, timeout=15, check=True)
            self.assertIn('error', json.loads(result.stdout))
            self.assertEqual(json.loads(result.stdout)['code'], 'endpoint_unavailable')
            self.assertEqual(result.stderr, '')

    def test_large_scrolling_page_keeps_visible_controls_and_terminal_choices(self):
        # Real dashboards have many controls/frames below the viewport. They
        # must not make the current page unusable before an API request.
        self.driver.evaluate('document.body.insertAdjacentHTML("beforeend", `<div style="position:absolute;top:10000px">${"<button>Offscreen</button>".repeat(500)}<iframe src="about:blank"></iframe></div>`)')
        observation=self.driver.observe(self.origin,{})
        self.assertFalse(any('Offscreen' in c['label'] for c in observation['candidates']))
        self.assertTrue(self.action(observation,'Set checkbox \u201cSafe checks\u201d')['applied'])
        # Many overlapping visible fields and supplied values used to exceed
        # the candidate ceiling, aborting the whole worker.
        self.driver.evaluate('document.body.insertAdjacentHTML("beforeend", `<div style="position:fixed;top:400px">${"<input aria-label=Fixture>".repeat(180)}</div>`)')
        observation=self.driver.observe(self.origin,{f'v{i}':str(i) for i in range(16)})
        self.assertEqual(len(observation['candidates']),255)
        self.assertEqual(observation['candidates'][-2]['id'],'finish')
        self.assertEqual(observation['candidates'][-1]['id'],'escalate')
        self.assertEqual(len({c['id'] for c in observation['candidates']}),255)
        self.assertTrue(any(c['kind']=='scroll' for c in observation['candidates']))

    def test_observation_waits_for_navigation_without_replaying_actions(self):
        from unittest.mock import patch
        original=self.driver.observe_once
        attempts=[]
        def navigating(origin, values):
            attempts.append(1)
            if len(attempts)<3: raise module.BrowserUnavailable('navigation')
            return original(origin,values)
        with patch.object(self.driver,'observe_once',side_effect=navigating), patch.object(self.driver,'act',side_effect=AssertionError('No action retry')):
            observation=self.driver.observe(self.origin,{})
        self.assertEqual(len(attempts),3)
        self.assertTrue(observation['snapshot_id'])

    def test_browser_errors_are_actionable_without_leaking_page_or_key(self):
        error=module.wire_error(RuntimeError('private URL sk-secret-token page text'))
        self.assertEqual(error['code'],'unavailable')
        self.assertNotIn('secret',json.dumps(error))
        self.driver.evaluate('document.body.insertAdjacentHTML("beforeend", `<iframe src="about:blank"></iframe>`)')
        with self.assertRaises(module.BrowserUnavailable) as caught:
            self.driver.observe(self.origin,{})
        self.assertEqual(caught.exception.code,'unsupported_frame')
        self.assertIn('ordinary computer tools',module.wire_error(caught.exception)['error'])
        self.assertIsNone(self.driver.snapshot)

    def login_page(self):
        self.driver.call('Page.navigate', {'url':'https://login.example.test/login?private-path'},self.driver.session)
        script = (ROOT / 'deploy/website-login.js').read_text()
        deadline = time.monotonic() + 5
        while True:
            try:
                info = self.driver.website_login(script, {'op':'login_inspect'})
                break
            except module.BrowserUnavailable:
                if time.monotonic() > deadline:
                    raise
                time.sleep(.05)
        self.assertEqual(set(info), {'origin','username','stamp'})
        self.assertEqual(info['origin'], 'https://login.example.test')
        self.assertTrue(info['username'])
        self.assertNotIn('private-path', json.dumps(info))
        return script, {**info, 'op':'login_submit',
                        'login':{'username':'test@example.test','password':'synthetic-only'}}

    def test_approved_website_login(self):
        script, request = self.login_page()
        # A separate connection matches production inspection and delivery.
        driver = module.Driver(self.directory.name, script)
        self.addCleanup(driver.ws.socket.close)
        self.assertEqual(driver.website_login(script, request), {'submitted': True})
        self.wait_for_login_result(driver)

    def wait_for_login_result(self, driver):
        deadline = time.monotonic()+5
        while time.monotonic()<deadline:
            try:
                result = driver.evaluate('document.body?.dataset.correct')
                if result is not None:
                    self.assertEqual(result, 'true')
                    return
            except module.BrowserUnavailable:
                pass
            time.sleep(.05)
        self.fail('Native form POST was not received')

    def test_website_login_does_not_fill_intercepted_or_invalid_forms(self):
        for change in [
            'form.onsubmit=e=>{e.preventDefault();document.body.dataset.empty=String(!form.elements.pass.value)}',
            'form.elements.pass.pattern="[0-9]{5}"',
            'form.onsubmit=()=>{form.setAttribute("action","/other")}'
        ]:
            script, request = self.login_page()
            self.driver.evaluate('(()=>{const form=document.forms[0];'+change+'})()')
            self.assertEqual(self.driver.website_login(script, request), {'submitted':False})
            self.assertTrue(self.driver.evaluate('document.forms[0].elements.pass.required && !document.forms[0].elements.pass.value'))
            self.assertNotEqual(self.driver.evaluate('document.body.dataset.empty'), 'false')

    def test_website_login_has_separate_driver_protocol(self):
        script, request = self.login_page()
        for enabled in [False, True]:
            commands = [{'op':'hello', 'protocol':1, 'observer':script, 'login':enabled},
                        {'op':'login_inspect'}, request]
            data = ''.join(json.dumps(cmd) + chr(10) for cmd in commands)
            result = subprocess.run(['python3', str(ROOT / 'deploy/browser-driver.py'), self.directory.name],
                                    input=data, capture_output=True, text=True, timeout=20, check=True)
            self.assertEqual(result.stderr, '')
            self.assertNotIn('private-path', result.stdout)
            self.assertNotIn('synthetic-only', result.stdout)
            self.assertNotIn('test@example.test', result.stdout)
            hello, checked, delivered = map(json.loads, result.stdout.splitlines())
            self.assertEqual(hello, {'protocol':1})
            if enabled:
                self.assertEqual(checked['stamp'], request['stamp'])
                self.assertEqual(delivered, {'submitted':True})
                self.wait_for_login_result(self.driver)
            else:
                self.assertIn('error', checked)
                self.assertIn('error', delivered)

    def test_website_login_refuses_changed_destination_and_unsupported_forms(self):
        script, request = self.login_page()
        for alter in [{'stamp':'0'*64}, {'origin':'https://different.example.test'}]:
            with self.assertRaises(module.BrowserUnavailable):
                self.driver.website_login(script, {**request, **alter})
        for expression in [
            'form.setAttribute("action","/other")', 'form.setAttribute("action","https://other.example.test/")',
            'form.method="get"', 'form.target="_blank"', 'form.elements.pass.hidden=true',
            'form.elements.pass.autocomplete="new-password"', 'form.elements.pass.type="text"',
            'form.insertAdjacentHTML("beforeend", `<input type="password">`)',
            'form.querySelector("button").formAction="https://different.example.test/"'
        ]:
            script, request = self.login_page()
            self.driver.evaluate('(()=>{const form=document.forms[0];'+expression+'})()')
            with self.assertRaises(module.BrowserUnavailable):
                self.driver.website_login(script, request)
            self.assertIsNone(self.driver.evaluate('document.body.dataset.correct'))
            self.assertTrue(self.driver.evaluate('document.forms[0].elements.pass.value === ""'))

    def test_authentication_views_do_not_produce_model_observations(self):
        observation = self.driver.observe(self.origin, {})
        self.driver.evaluate('document.getElementById("secret").parentElement.hidden=false')
        receipt = self.action(observation, 'Set checkbox \u201cSafe checks\u201d')
        self.assertFalse(receipt['applied'])
        self.assertFalse(receipt['uncertain'])
        with self.assertRaises(RuntimeError):
            self.driver.observe(self.origin, {})
        self.assertIsNone(self.driver.snapshot)



if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--chrome', required=True)
    parser.add_argument('--node', default='node')
    parser.add_argument('--playwright-module', default='playwright')
    parser.add_argument('--test', action='append', default=[])
    args = parser.parse_args()
    CHROME = args.chrome
    NODE = args.node
    PLAYWRIGHT_MODULE = args.playwright_module
    unittest.main(argv=[__file__, *args.test], verbosity=2)
