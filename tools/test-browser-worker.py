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
from unittest.mock import patch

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
  // Observe only paths. Never persist request bodies or expose them to the page.
  const posts=[];
  let flow,variant,authenticated;
  context.on('request', request=>{
    if(request.method()==='POST')posts.push(new URL(request.url()).pathname);
  });
  await context.exposeFunction('fixturePostPaths',()=>posts.slice());
  const html=(route,body)=>route.fulfill({contentType:'text/html',body});
  const passwordStep=`<!doctype html><form method="post" action="/two-session">
      <input type="password" name="pass" autocomplete="current-password" required>
      <button type="submit">Sign in</button></form>`;
  // A script-driven site: one page, no form action or field names, buttons that
  // wait for input, and controlled fields that ignore events without a change.
  const scripted=`<!doctype html><title>Files</title><div id="root"></div><script>
    const root=document.getElementById('root'),kind=new URL(location.href).searchParams.get('case');
    const wait=ms=>new Promise(r=>setTimeout(r,ms)),values={};
    const control=(field,done)=>{
      const own=Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value');let last='';
      Object.defineProperty(field,'value',{configurable:true,get(){return own.get.call(this)},set(v){last=v;own.set.call(this,v)}});
      field.addEventListener('input',()=>{const v=own.get.call(field);if(v===last)return;last=v;values[field.type]=v;done()});
    };
    const form=(body,next)=>{
      root.innerHTML='<form class="login-form">'+body+'</form>';
      const f=root.firstChild,b=f.querySelector('[type=submit]');b.disabled=true;
      const update=()=>setTimeout(()=>{b.disabled=![...f.querySelectorAll('input:not([type=checkbox])')].every(x=>x.value)},120);
      for(const i of f.querySelectorAll('input:not([type=checkbox])'))control(i,update);
      f.onsubmit=e=>{e.preventDefault();b.disabled=true;next(f,b)};
    };
    const email='<input id="login-form_username" type="email" autocomplete="username"><label><input type="checkbox">Remember me</label><button type="submit">Continue</button>';
    const pass='<p>Signing in as you</p><input id="login-form_password" type="password" autocomplete="current-password"><button type="button" id="forgot-password">Forgot password?</button><button type="submit"><span>Sign in</span></button><button type="button">Sign in with Google</button>';
    const fail=(f,b)=>{f.insertAdjacentHTML('beforebegin','<div role="alert">Unable to sign in</div>');b.disabled=false};
    form(email,async()=>{
      await wait(300);
      if(kind==='code'){root.innerHTML='<input autocomplete="one-time-code">';return}
      form(pass,async(f,b)=>{
        window.tries=(window.tries||0)+1;
        await wait(kind==='slow'?4000:300);
        if(kind==='hang')return;
        const right=values.email==='test@example.test'&&values.password==='synthetic-only';
        if(!right||kind==='reject'&&window.tries===1)return fail(f,b);
        if(kind==='mfa'){root.innerHTML='<form><input autocomplete="one-time-code"><button>Verify</button></form>';return}
        await fetch('/acme/session',{method:'POST',body:'{}'});location.href='/acme/home';
      });
    });
  </script>`;
  await context.route('https://other.example.test/**',route=>html(route,passwordStep));
  await context.route('https://login.example.test/**', async route=>{
    const request=route.request(),url=new URL(request.url()),path=url.pathname;
    if(path==='/acme/login'){posts.length=0;return html(route,scripted)}
    if(path==='/acme/session')return route.fulfill({json:{}});
    if(path==='/acme/home')return html(route,'<body data-correct="true"><h1>Files</h1><input type="search"></body>');
    if(path==='/login'&&url.searchParams.has('fixture')){
      if(flow!==request.url()){
        flow=request.url();variant=url.searchParams.get('case');posts.length=0;authenticated=false;
      }
      if(authenticated)return html(route,'<body data-correct="true">Reloaded</body>');
      if(url.searchParams.get('fixture')==='two')return html(route,`<!doctype html>
        <form method="post" action="/identifier">
          <input type="email" name="username" autocomplete="username" required>
          <button type="submit">Continue</button></form>`);
      return html(route,`<!doctype html><meta name="apple-mobile-web-app-title" content="Docmost">
        <form><input id="email" type="email" autocomplete="email" required>
          <input id="password" type="password" autocomplete="current-password" required>
          <a href="/forgot-password">Forgot password?</a><button type="submit">Sign in</button></form>
        <script>
          document.addEventListener('input',e=>{if(e.target.id==='password')document.body.dataset.typed='yes'});
          document.forms[0].onsubmit=e=>{e.preventDefault();document.body.dataset.typed='yes'};
        </script>`);
    }
    if(path==='/api/auth/login'){
      const empty=await request.frame().evaluate(()=>document.querySelector('input[type=password]')?.value===''&&!document.body.dataset.typed);
      let data;
      try{data=request.postDataJSON()}catch{}
      const valid=request.method()==='POST'&&request.headers()['content-type']?.includes('application/json')&&
        empty&&data?.email==='test@example.test'&&data.password==='synthetic-only'&&
        Object.keys(data).sort().join(',')==='email,password';
      if(!valid)return route.fulfill({status:400,body:'invalid fixture request'});
      if(variant==='redirect')return route.fulfill({status:307,headers:{location:'/unexpected'},body:''});
      if(variant==='invalid')return route.fulfill({status:401,json:{success:false,status:401}});
      if(variant==='unknown')return route.fulfill({json:{unexpected:true}});
      if(variant==='mfa')return route.fulfill({json:{success:true,status:200,data:{userHasMfa:true}}});
      authenticated=true;
      return variant==='wrapper'?route.fulfill({json:{success:true,status:200}}):route.fulfill({status:200,body:''});
    }
    if(path==='/login/mfa')return html(route,'<body data-correct="true"><input autocomplete="one-time-code"></body>');
    if(path==='/identifier'){
      const form=new URLSearchParams(request.postData());
      if(request.method()!=='POST'||form.get('username')!=='test@example.test'||form.size!==1)
        return html(route,'<body>Invalid identifier request</body>');
      if(variant==='stalled')return route.fulfill({status:204,body:''});
      if(variant==='other')return html(route,'<script>location.replace("https://other.example.test/password")</script>');
      if(variant==='slow')return html(route,passwordStep+`
        <script>
          document.forms[0].hidden=true;
          setTimeout(()=>document.forms[0].hidden=false,5700);
        </script>`);
      return html(route,passwordStep);
    }
    if(path==='/two-session'){
      const form=new URLSearchParams(request.postData());
      const ok=request.method()==='POST'&&form.size===1&&form.get('pass')==='synthetic-only';
      return html(route,'<body data-correct="'+ok+'">Done</body>');
    }
    if (request.url()==='https://login.example.test/session') {
      const data=new URLSearchParams(request.postData());
      const ok=request.method()==='POST'&&data.get('pass')==='synthetic-only'&&
        data.get('account')==='test@example.test'&&
        data.get('action')==='login'&&data.get('formValue')==='preserved';
      return route.fulfill({contentType:'text/html',body:'<body data-correct="'+ok+'">Result</body>'});
    }
    return route.fulfill({
      contentType:'text/html',
      body:`<!doctype html><form method="post" action="/session">
        <input type="email" name="account" required><input type="password" name="pass" required>
        <input type="hidden" name="formValue" value="preserved">
        <button name="action" value="login">Sign in</button></form>`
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
        # The production read must tolerate navigation without a fixture retry.
        info = self.driver.website_login(script, {'op':'login_inspect'})
        self.assertEqual(set(info), {'origin','username','stamp'})
        self.assertEqual(info['origin'], 'https://login.example.test')
        self.assertTrue(info['username'])
        self.assertNotIn('private-path', json.dumps(info))
        return script, {**info, 'op':'login_submit',
                        'login':{'username':'test@example.test','password':'synthetic-only'}}

    def change_form(self, change):
        self.driver.evaluate('(()=>{const form=document.forms[0];'+change+'})()')

    def login_fixture(self, name, variant):
        url = f'https://login.example.test/login?fixture={name}&case={variant}'
        self.driver.call('Page.navigate', {'url':url}, self.driver.session)
        script = (ROOT / 'deploy/website-login.js').read_text()
        info = self.driver.website_login(script, {'op':'login_inspect'})
        self.assertEqual(set(info), {'origin','username','stamp','step'})
        self.assertEqual(info['step'], 'identifier' if name == 'two' else 'docmost')
        self.assertEqual(info['origin'], 'https://login.example.test')
        self.assertTrue(info['username'])
        self.assertEqual(self.driver.evaluate('window.fixturePostPaths()'), [])
        return script, {'origin':info['origin'], 'stamp':info['stamp']}

    def test_login_icon_is_local_raster_and_never_in_a_passive_hint(self):
        script, approval = self.login_fixture('docmost', 'icon')
        self.driver.evaluate("""(()=>{
            const link=document.createElement('link'),canvas=document.createElement('canvas');
            canvas.width=canvas.height=16;link.rel='icon';link.href=canvas.toDataURL();
            document.head.append(link);return true;
        })()""")
        observed = self.driver.website_login(script, {'op':'login_inspect'})
        self.assertEqual(observed['stamp'], approval['stamp'])
        self.assertTrue(observed['icon'].startswith('data:image/png;base64,iVBORw0KGgo'))
        self.assertNotIn('icon', self.driver.website_login(script, {'op':'login_inspect','wait':False}))
        self.driver.evaluate("""document.querySelector('link[rel=icon]').href='https://other.example.test/favicon.ico'""")
        self.assertNotIn('icon', self.driver.website_login(script, {'op':'login_inspect'}))

    def test_docmost_private_sign_in(self):
        for variant in ['empty', 'wrapper', 'legacy', 'mfa', 'redirect', 'invalid', 'unknown']:
            with self.subTest(variant=variant):
                script, approval = self.login_fixture('docmost', variant)
                if variant == 'legacy':
                    self.change_form('for(const f of form.querySelectorAll("input"))f.removeAttribute("autocomplete");document.getElementById("password").id="mantine-generated"')
                    info = self.driver.website_login(script, {'op':'login_inspect'})
                    self.assertEqual(info['step'], 'docmost')
                    approval['stamp'] = info['stamp']
                reply = self.driver.website_login(script, {
                    **approval, 'op':'login_submit',
                    'login':{'username':'test@example.test', 'password':'synthetic-only'}
                })
                success = variant in ('empty','wrapper','legacy')
                expected = {'submitted':success}
                if variant in ('mfa','invalid'):
                    expected['reason'] = 'verification' if variant == 'mfa' else 'declined'
                self.assertEqual(reply, expected)
                if success or variant == 'mfa':
                    self.wait_for_login_result(self.driver)
                    self.assertEqual(self.driver.evaluate('location.pathname'), '/login' if success else '/login/mfa')
                else:
                    self.assertTrue(self.driver.evaluate('document.getElementById("password").value==="" && !document.body.dataset.typed'))
                self.assertEqual(self.driver.evaluate('window.fixturePostPaths()'), ['/api/auth/login'])

    def test_docmost_lookalikes_do_not_qualify(self):
        for i, change in enumerate([
            'document.querySelector("meta").remove()',
            'form.querySelector("a").href="https://other.example.test/forgot-password"',
            'form.querySelector("button").formAction="/different"',
            'history.replaceState(null, "", "/register")',
            'document.getElementById("password").autocomplete="off"',
        ]):
            with self.subTest(change=change):
                script, _ = self.login_fixture('docmost', 'lookalike'+str(i))
                self.change_form(change)
                info = self.driver.website_login(script, {'op':'login_inspect', 'wait':False})
                # Only the real page may use Docmost's own sign-in request.
                if 'formAction' in change:
                    self.assertEqual(info, {'reason':'unsupported', 'origin':'https://login.example.test'})
                else:
                    self.assertEqual(set(info), {'origin','username','stamp'})
                self.assertEqual(self.driver.evaluate('window.fixturePostPaths()'), [])

    def test_login_identifier_returns_fresh_password_step(self):
        script, approval = self.login_fixture('two', 'native')
        follow = self.driver.website_login(script, {
            **approval, 'op':'login_identifier', 'username':'test@example.test'
        })
        self.assertEqual(set(follow), {'origin','username','stamp'})
        self.assertEqual(follow['origin'], approval['origin'])
        self.assertNotEqual(follow['stamp'], approval['stamp'])
        self.assertFalse(follow['username'])
        self.assertEqual(self.driver.evaluate('window.fixturePostPaths()'), ['/identifier'])
        request = {'op':'login_submit', 'login':{'username':'', 'password':'synthetic-only'}}
        with self.assertRaises(module.BrowserUnavailable):
            self.driver.website_login(script, {**request, **approval})
        self.assertEqual(self.driver.website_login(script, {**request, **follow}), {'submitted':True})
        self.wait_for_login_result(self.driver)
        self.assertEqual(self.driver.evaluate('window.fixturePostPaths()'), ['/identifier','/two-session'])

    def test_login_identifier_waits_for_a_slow_password_step(self):
        script, approval = self.login_fixture('two', 'slow')
        follow = self.driver.website_login(script, {
            **approval, 'op':'login_identifier', 'username':'test@example.test'
        })
        self.assertEqual(follow['origin'], approval['origin'])
        self.assertFalse(follow['username'])
        self.assertEqual(self.driver.evaluate('window.fixturePostPaths()'), ['/identifier'])

    def test_login_identifier_rejects_changed_origin_or_stalled_step(self):
        for variant in ['other','stalled']:
            with self.subTest(variant=variant):
                script, approval = self.login_fixture('two', variant)
                with self.assertRaises(module.BrowserUnavailable):
                    self.driver.website_login(script, {
                        **approval, 'op':'login_identifier', 'username':'test@example.test'
                    })
                self.assertEqual(self.driver.evaluate('window.fixturePostPaths()'), ['/identifier'])
                self.assertEqual(self.driver.evaluate('location.hostname'),
                                 'other.example.test' if variant == 'other' else 'login.example.test')

    def test_login_inspection_waits_for_delayed_fields_and_never_replays_submission(self):
        script, request = self.login_page()
        self.change_form('form.elements.pass.hidden=true;setTimeout(()=>form.elements.pass.hidden=false,2400)')
        self.assertEqual(self.driver.website_login(script, {'op':'login_inspect'})['stamp'], request['stamp'])
        for op in ('login_identifier', 'login_submit'):
            with patch.object(self.driver, 'login_once', side_effect=module.BrowserUnavailable('navigation')) as attempt:
                with self.assertRaises(module.BrowserUnavailable):
                    self.driver.website_login(script, {**request, 'op':op})
                attempt.assert_called_once()

    def test_login_inspection_recovers_from_focus_and_document_changes(self):
        script, request = self.login_page()
        inspect = {'op':'login_inspect'}
        call = self.driver.call
        # One immediate check, then a waiting check that loses focus and
        # briefly sees no document before the same form becomes available.
        transient = ['focus', 'focus', 'document']

        def interrupted(method, params=None, session=None):
            if method == 'Target.getTargets' and 'focus' in transient:
                transient.remove('focus')
                return {'targetInfos': []}
            if method == 'Runtime.evaluate' and params['expression'] == 'document' and 'document' in transient:
                transient.remove('document')
                return {'result': {'type':'undefined'}, 'exceptionDetails': {}}
            return call(method, params, session)

        with patch.object(self.driver, 'call', side_effect=interrupted):
            self.assertEqual(self.driver.website_login(script, {**inspect, 'wait':False}), {'reason':'not_focused'})
            self.assertEqual(transient, ['focus', 'document'])
            self.assertEqual(self.driver.website_login(script, inspect)['stamp'], request['stamp'])
        self.assertEqual(transient, [])

    def test_login_inspection_returns_only_closed_reasons(self):
        for reason, change in [
            ('identifier', 'form.elements.pass.remove();form.querySelector("button").textContent="Send";history.replaceState(null,"","/contact")'),
            ('no_password', 'form.remove()'),
            ('embedded', 'form.outerHTML="<iframe></iframe>"'),
            ('verification', 'form.elements.pass.name="otp"'),
            ('verification', 'form.elements.pass.autocomplete="one-time-code"'),
            ('verification', 'form.insertAdjacentHTML("beforeend",\'<input name="verificationCode">\')'),
            ('new_password', 'form.elements.pass.autocomplete="new-password"'),
            ('new_password', 'form.elements.pass.name="confirmPassword"'),
            ('new_password', 'form.querySelector("button").textContent="Create account"'),
            ('new_password', 'history.replaceState(null,"","/register")'),
            ('filled', 'form.elements.pass.value="never-echo"'),
            ('multiple', 'form.insertAdjacentHTML("beforeend","<button>Continue</button>")'),
            ('multiple', 'form.insertAdjacentHTML("afterend","<form><input type=password></form>")'),
            ('unsupported', 'form.method="get"'),
            ('unsupported', 'form.action="https://different.example.test/"'),
            ('unsupported', 'form.querySelector("button").formAction="/different"'),
            ('unsupported', 'form.querySelector("button").formMethod="get"'),
            ('unsupported', 'form.querySelector("button").formTarget="_blank"'),
            ('unsupported', 'form.elements.pass.readOnly=true'),
            ('unsupported', 'form.querySelector("button").textContent="Subscribe";form.replaceWith(...form.children)'),
            ('identifier', 'form.elements.pass.remove();form.querySelector("button").textContent="Email me a link"'),
            ('identifier', 'form.elements.pass.remove();history.replaceState(null,"","/reset-password/login")'),
            ('identifier', 'form.elements.pass.remove();form.insertAdjacentHTML("afterend","<form><input type=email name=newsletter></form>")'),
        ]:
            with self.subTest(reason=reason, change=change):
                script, _ = self.login_page()
                self.change_form(change)
                result = self.driver.website_login(script, {'op':'login_inspect','wait':False})
                self.assertEqual(result, {'reason':reason, 'origin':'https://login.example.test'})

    def test_login_recognizes_native_variants(self):
        for change in [
            'form.noValidate=true',
            'form.querySelector("button").formNoValidate=true',
            'form.elements.account.value="test@example.test";form.elements.account.readOnly=true',
            'form.querySelector("button").formAction="/session";form.querySelector("button").formMethod="post"',
            'form.elements.pass.autocomplete="current-password";form.insertAdjacentHTML("afterend",\'<form><input type=password autocomplete=new-password></form>\')',
        ]:
            with self.subTest(change=change):
                script, request = self.login_page()
                self.change_form(change)
                info = self.driver.website_login(script, {'op':'login_inspect'})
                self.assertEqual(info.get('origin'), request['origin'])
                self.assertEqual(self.driver.website_login(script, {**request, **info}), {'submitted':True})
                self.wait_for_login_result(self.driver)

    def test_login_variants_do_not_override_selected_accounts_or_invalid_fields(self):
        for change in [
            'form.elements.account.value="other@example.test";form.elements.account.readOnly=true',
            'form.noValidate=true;form.elements.account.pattern="x+"',
            'form.querySelector("button").formNoValidate=true;form.elements.pass.pattern="x+"',
        ]:
            script, request = self.login_page()
            self.change_form(change)
            info = self.driver.website_login(script, {'op':'login_inspect'})
            self.assertEqual(info.get('origin'), request['origin'])
            self.assertEqual(self.driver.website_login(script, {**request, **info}), {'submitted':False})
            self.assertTrue(self.driver.evaluate('document.forms[0].elements.pass.required && !document.forms[0].elements.pass.value'))

    def test_approved_website_login(self):
        script, request = self.login_page()
        # A separate connection matches production inspection and delivery.
        driver = module.Driver(self.directory.name, script, self.driver.display)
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

    def scripted_page(self, case):
        self.driver.call('Page.navigate', {'url':'https://login.example.test/acme/login?case='+case}, self.driver.session)
        script = (ROOT / 'deploy/website-login.js').read_text()
        info = self.driver.website_login(script, {'op':'login_inspect'})
        self.assertEqual((info['origin'], info['username'], info['step']), ('https://login.example.test', True, 'identifier'))
        follow = self.driver.website_login(script, {'op':'login_identifier', 'username':'test@example.test',
                                                    'origin':info['origin'], 'stamp':info['stamp']})
        return script, follow

    def submit(self, script, page, password='synthetic-only', username=''):
        return self.driver.website_login(script, {'op':'login_submit', 'origin':page['origin'], 'stamp':page['stamp'],
            'login':{'username':username, 'password':password, 'expected_account':'test@example.test'}})

    def assert_no_login_left(self):
        self.assertTrue(self.driver.evaluate(
            '[...document.querySelectorAll("input")].every(i=>!["synthetic-only","wrong-password"].includes(i.value))'))

    def test_scripted_two_step_sign_in(self):
        for case in ('ok', 'slow'):
            with self.subTest(case=case):
                script, page = self.scripted_page(case)
                self.assertEqual(set(page), {'origin', 'username', 'stamp'})
                self.assertFalse(page['username'])
                self.assertEqual(self.submit(script, page), {'submitted':True})
                self.wait_for_login_result(self.driver)
                self.assertEqual(self.driver.evaluate('window.fixturePostPaths()'), ['/acme/session'])

    def test_scripted_sign_in_reports_a_decline_and_allows_a_correction(self):
        script, page = self.scripted_page('reject')
        reply = self.submit(script, page, 'wrong-password')
        self.assertEqual((reply['submitted'], reply['reason']), (False, 'declined'))
        self.assertEqual(set(reply['page']), {'origin', 'username', 'stamp'})
        self.assert_no_login_left()
        self.assertEqual(self.driver.evaluate('window.tries'), 1)
        self.assertEqual(self.submit(script, reply['page']), {'submitted':True})
        self.wait_for_login_result(self.driver)

    def test_scripted_sign_in_stops_at_verification_and_never_leaves_a_password(self):
        script, page = self.scripted_page('mfa')
        self.assertEqual(self.submit(script, page), {'submitted':False, 'reason':'verification'})
        _, reply = self.scripted_page('code')
        self.assertEqual(reply, {'reason':'verification', 'origin':'https://login.example.test'})
        script, page = self.scripted_page('hang')
        self.assertEqual(self.submit(script, page), {'submitted':False})
        self.assert_no_login_left()
        self.assertEqual(self.driver.evaluate('window.tries'), 1)

    def test_scripted_variants(self):
        done = 'document.body.innerHTML="Signed in"'
        good = 'pass.value==="synthetic-only"&&user.value==="test@example.test"'
        setup = 'const pass=form.elements.pass,user=form.elements.account,button=form.querySelector("button");'
        for name, change in [
            ('intercepted', f'form.onsubmit=e=>{{e.preventDefault();if({good}){done}}}'),
            ('no method', f'form.removeAttribute("method");form.removeAttribute("action");form.onsubmit=e=>{{e.preventDefault();if({good}){done}}}'),
            ('no form', f'button.type="button";button.onclick=()=>{{if({good}){done}}};form.replaceWith(...form.children);document.body.insertAdjacentHTML("afterbegin","<input type=text name=search>")'),
            ('no button', f'button.remove();form.onsubmit=e=>{{e.preventDefault();if({good}){done}}}'),
            ('several buttons', f'form.insertAdjacentHTML("afterbegin","<button>Sign in with SSO</button>");form.onsubmit=e=>{{e.preventDefault();if(e.submitter===button&&{good}){done}}}'),
            ('web component', f'const host=document.createElement("div"),root=host.attachShadow({{mode:"open"}});form.onsubmit=e=>{{e.preventDefault();if({good}){done}}};root.append(form);document.body.append(host)'),
        ]:
            with self.subTest(name=name):
                script, _ = self.login_page()
                self.change_form(setup + change)
                info = self.driver.website_login(script, {'op':'login_inspect'})
                self.assertIn('stamp', info)
                self.assertEqual(self.submit(script, info, username='test@example.test'), {'submitted':True})
                self.assertEqual(self.driver.evaluate('document.body.textContent'), 'Signed in')

    def test_website_login_never_sends_or_keeps_an_unsafe_submission(self):
        for change in [
            # Nothing takes the submission, so it would put the password in the address.
            'form.removeAttribute("method");form.removeAttribute("action")',
            'form.onsubmit=()=>{form.setAttribute("action","https://other.example.test/")}',
            'form.elements.pass.pattern="[0-9]{5}"',
            'form.elements.pass.maxLength=4',
            'form.elements.pass.oninput=e=>e.target.value=""',
            'form.elements.account.oninput=()=>{form.action="/elsewhere"}',
        ]:
            with self.subTest(change=change):
                script, _ = self.login_page()
                self.change_form(change)
                info = self.driver.website_login(script, {'op':'login_inspect'})
                before = self.driver.evaluate('location.href')
                reply = self.submit(script, info, username='test@example.test')
                self.assertFalse(reply['submitted'])
                self.assertEqual(self.driver.evaluate('location.href'), before)
                self.assertTrue(self.driver.evaluate('document.forms[0].elements.pass.required'))
                self.assert_no_login_left()

    def test_native_sign_in_page_returned_again_is_a_decline(self):
        script, _ = self.login_page()
        self.change_form('form.action="/login-again"')
        info = self.driver.website_login(script, {'op':'login_inspect'})
        reply = self.submit(script, info, username='test@example.test')
        self.assertEqual((reply['submitted'], reply['reason']), (False, 'declined'))
        self.assertTrue(reply['page']['username'])
        self.assertNotEqual(reply['page']['stamp'], info['stamp'])
        self.assert_no_login_left()

    def login_wire(self, script, enabled, *operations):
        hello = {'op':'hello', 'protocol':1, 'observer':script, 'login':enabled}
        data = ''.join(json.dumps(cmd) + chr(10) for cmd in [hello, *operations])
        args = ['python3', str(ROOT / 'deploy/browser-driver.py'), self.directory.name]
        if self.driver.display:
            args.append(self.driver.display)
        result = subprocess.run(args, input=data, capture_output=True, text=True, timeout=40, check=True)
        self.assertEqual(result.stderr, '')
        for private in ('private-path','synthetic-only','test@example.test','?fixture='):
            self.assertNotIn(private, result.stdout)
        start, *responses = map(json.loads, result.stdout.splitlines())
        self.assertEqual(start, {'protocol':1})
        self.assertEqual(len(responses), len(operations))
        return responses

    def test_login_wire_restricts_both_new_flows_to_the_owner(self):
        for step, variant in [('two','wire'), ('docmost','wire')]:
            script, approval = self.login_fixture(step, variant)
            command = {**approval, 'op':'login_identifier', 'username':'test@example.test'} if step=='two' else {
                **approval, 'op':'login_submit', 'login':{'username':'test@example.test','password':'synthetic-only'}
            }
            for enabled in (False, True):
                checked, delivered = self.login_wire(script, enabled, {'op':'login_inspect'}, command)
                if not enabled:
                    self.assertIn('error', checked)
                    self.assertIn('error', delivered)
                    self.assertEqual(self.driver.evaluate('window.fixturePostPaths()'), [])
                elif step=='two':
                    self.assertEqual(checked['step'], 'identifier')
                    self.assertEqual(set(delivered), {'origin','username','stamp'})
                    self.assertFalse(delivered['username'])
                else:
                    self.assertEqual(checked['step'], 'docmost')
                    self.assertEqual(delivered, {'submitted': True})
                    self.wait_for_login_result(self.driver)

    def test_website_login_has_separate_driver_protocol(self):
        script, request = self.login_page()
        for enabled in [False, True]:
            checked, delivered = self.login_wire(script, enabled, {'op':'login_inspect'}, request)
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
