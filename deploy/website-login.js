// Owner-only, invoked with arguments by value in an isolated browser world.
// Never include page content or login data in a returned receipt.
// Fills a sign-in form the way a password manager does, then presses its button.
async function websiteLogin(expected, login) {
  const nativeForm = (form, name) => Reflect.get(HTMLFormElement.prototype, name, form);
  // Web components keep their fields in open shadow roots.
  const all = (selector, root = document, found = []) => {
    for (const element of root.querySelectorAll('*')) {
      if (element.matches(selector)) found.push(element);
      if (element.shadowRoot) all(selector, element.shadowRoot, found);
    }
    return found;
  };
  const shown = element => element.isConnected && !element.closest('[inert]') && element.getClientRects().length > 0 &&
    element.checkVisibility({checkOpacity:true,checkVisibilityCSS:true});
  const visible = element => shown(element) && !element.matches(':disabled');
  const inert = button => button.matches(':disabled') || button.getAttribute('aria-disabled') === 'true';
  const label = button => (button.textContent.trim() || button.value || button.getAttribute('aria-label') || '')
    .replace(/\s+/g, ' ').trim();
  const proceeds = button => /^(?:log ?-?in|sign ?-?in|log ?-?on|sign ?-?on|continue|next|submit|proceed)$/i.test(label(button));
  // Prefer the form's only submit button. With several, use the one that plainly
  // signs in, never "Sign in with another provider". Undefined means unclear.
  const chooseSubmit = (form, field) => {
    const pressable = 'button,input[type=submit],input[type=button],input[type=image],[role=button]';
    if (form) {
      const submits = [...nativeForm(form, 'elements')].concat([...form.querySelectorAll('input[type=image]')])
        .filter(f => ['submit','image'].includes(f.type) && shown(f));
      if (submits.length === 1) return submits[0];
      const named = (submits.length ? submits : [...form.querySelectorAll(pressable)].filter(shown)).filter(proceeds);
      if (named.length === 1) return named[0];
      // Pressing Enter in the field is what remains.
      return submits.length || named.length ? undefined : null;
    }
    for (let root = field.parentNode || field.getRootNode().host; root; root = root.parentNode || root.host) {
      const named = all(pressable, root).filter(b => shown(b) && proceeds(b));
      if (named.length) return named.length === 1 ? named[0] : undefined;
    }
    return undefined;
  };
  // Scripts usually handle these forms, but the page's own declaration must
  // still not send a login to another site, another tab or a URL.
  const route = (form, submit) => {
    if (!form) return {href:'',method:''};
    if (!['','_self'].includes(nativeForm(form, 'target').toLowerCase()) || document.querySelector('base[target]')) return null;
    if (form.hasAttribute('method') && nativeForm(form, 'method') !== 'post') return null;
    const destination = new URL(nativeForm(form, 'action'));
    const script = destination.protocol === 'javascript:';
    if (!script && (destination.origin !== location.origin || destination.username || destination.password)) return null;
    if (submit?.hasAttribute('formaction') && submit.formAction !== destination.href ||
        submit?.hasAttribute('formmethod') && submit.formMethod !== 'post' ||
        submit?.hasAttribute('formtarget') && submit.formTarget.toLowerCase() !== '_self' ||
        submit?.hasAttribute('formenctype')) return null;
    return {href:script ? '' : destination.href,method:nativeForm(form, 'method')};
  };
  const inspect = (delivering = false) => {
    if (document !== this || !isSecureContext || location.protocol !== 'https:' || window !== top ||
        new URL(location.href).username || new URL(location.href).password) return 'unsupported';
    if (!document.hasFocus() || document.visibilityState !== 'visible') return 'not_focused';
    if (document.readyState === 'loading') return 'loading';
    const hints = field => (field.getAttribute('autocomplete') || '').toLowerCase().split(/\s+/);
    const purpose = field => (field.name + ' ' + field.id).replace(/([a-z])([A-Z])/g, '$1 $2').toLowerCase();
    const verification = f => hints(f).some(h => ['one-time-code','cc-csc','cc-number'].includes(h)) ||
      /(?:^|[^a-z])(?:otp|totp|mfa|2fa|pin|cvv|cvc|passcode|security.?code|verification.?code)(?:$|[^a-z])/.test(purpose(f));
    const newPassword = f => hints(f).includes('new-password') ||
      /(?:new|confirm|repeat|reset).?(?:pass|pwd)|(?:password|pwd).?(?:confirm|repeat)/.test(purpose(f));
    const isText = f => f instanceof HTMLInputElement && ['text','email','tel'].includes(f.type);
    const names = f => isText(f) && (f.type === 'email' || hints(f).includes('username') ||
      /(?:user.?name|email|identifier|login)/.test(purpose(f)));
    const elsewhere = /(?:^|[^a-z])(?:reset|recover|forgot|create|sign.?up|register|subscribe|newsletter|invite)/i;
    const known = all('input');
    const inputs = known.filter(visible);
    const passwords = inputs.filter(f => f.type === 'password');
    if (!passwords.length) {
      if (inputs.some(verification)) return 'verification';
      const ids = inputs.filter(names);
      if (ids.length) {
        // A lone email input might also be a newsletter or reset form. Only
        // advance a positively identified username step of a sign-in.
        // Some sites keep a hidden password only for password managers.
        if (known.some(f => f.type === 'password' && f.getAttribute('aria-hidden') !== 'true' && f.tabIndex !== -1)) return 'loading';
        const user = ids[0], form = user.form;
        if (ids.length !== 1 || user.readOnly) return 'identifier';
        const fields = form ? [...nativeForm(form, 'elements')] : [user];
        if (fields.some(f => f !== user && visible(f) &&
            (f instanceof HTMLTextAreaElement || f instanceof HTMLSelectElement ||
            (f instanceof HTMLInputElement && !['submit','button','checkbox','image'].includes(f.type))))) return 'identifier';
        const submit = chooseSubmit(form, user), to = route(form, submit);
        const signsIn = /(?:^|[^a-z])(?:log-?in|sign-?in|log-?on|sign-?on|auth|sso|oauth2?|authorize|identifier|accounts?)(?:$|[^a-z])/i;
        if (submit === undefined || !to || elsewhere.test(location.pathname) || to.href && elsewhere.test(new URL(to.href).pathname) ||
            submit && (elsewhere.test(label(submit)) || /(?:magic|email).?link/i.test(label(submit))) ||
            (user.name && fields.some(f => f !== user && f.name === user.name)) ||
            !(hints(user).includes('username') ||
              signsIn.test(location.hostname + location.pathname) && (!submit || proceeds(submit)))) return 'identifier';
        return {form,user,submit,signature:[location.origin,true,'identifier',location.href,to.href,to.method,
          user.name,user.id,user.type]};
      }
      if (all('iframe').some(visible)) return 'embedded';
      return 'no_password';
    }
    // A separate registration form may be visible alongside the login.
    // Only disambiguate when the website explicitly identifies both roles.
    const current = passwords.filter(p => hints(p).includes('current-password'));
    if (passwords.length > 1 && (current.length !== 1 ||
        passwords.some(p => p !== current[0] &&
          (!p.form || p.form === current[0].form || !hints(p).includes('new-password'))))) return 'multiple';
    const password = current[0] || passwords[0], form = password.form;
    if (verification(password)) return 'verification';
    if (newPassword(password)) return 'new_password';
    if (password.value && !delivering) return 'filled';
    if (password.readOnly) return 'unsupported';
    // Named controls (e.g. a button named "action") can shadow form properties.
    const fields = form ? [...nativeForm(form, 'elements')] : known.filter(f => !f.form);
    if (fields.filter(f => f.type === 'password' && (form || visible(f))).length !== 1) return 'multiple';
    if (fields.some(f => f instanceof HTMLInputElement && (hints(f).includes('one-time-code') ||
        (visible(f) && verification(f))))) return 'verification';
    if (fields.some(f => /new-password/i.test(f.autocomplete))) return 'new_password';
    let users = fields.filter(f => isText(f) && visible(f));
    // Without a form, the page's other inputs (such as search) are in view too.
    if (!form) users = users.filter(names);
    if (users.length > 1) return 'multiple';
    const user = users[0];
    if (user && user.readOnly && !user.value) return 'unsupported';
    const submit = chooseSubmit(form, password);
    if (submit === undefined) return form ? 'multiple' : 'unsupported';
    // Never open a new account with a saved login.
    if (submit && elsewhere.test(label(submit)) ||
        elsewhere.test(location.pathname) && !hints(password).includes('current-password')) return 'new_password';
    // Docmost's React form has no native method/action or field names. Use
    // only its fixed same-origin login route, never a URL supplied by a page.
    if (form && submit && !form.hasAttribute('action') && !form.hasAttribute('method') &&
        /^\/login\/?$/.test(location.pathname) && passwords.length === 1 &&
        user?.type === 'email' && user.id === 'email' && !user.readOnly &&
        ((password.id === 'password' && hints(password).includes('current-password') &&
          (hints(user).includes('email') || hints(user).includes('username'))) ||
         // Older Docmost builds omit both autocomplete attributes and let
         // the component library allocate the password input id.
         (!password.hasAttribute('autocomplete') && !user.hasAttribute('autocomplete'))) &&
        document.querySelector('meta[name="apple-mobile-web-app-title" i][content="Docmost" i]') &&
        [...form.querySelectorAll('a[href]')].some(a=>a.href === location.origin+'/forgot-password') &&
        !['formaction','formmethod','formtarget','formenctype'].some(a=>submit.hasAttribute(a))) {
      return {form,user,password,submit,signature:[location.origin,true,'docmost',location.href,user.name,password.name]};
    }
    const to = route(form, submit);
    if (!to) return 'unsupported';
    if ((password.name && fields.some(f => f !== password && f.name === password.name)) ||
        (user?.name && fields.some(f => f !== user && f.name === user.name))) return 'multiple';
    return {form,user,password,submit,signature:[location.origin,!!user,'form',location.href,to.href,to.method,
      user?.name || '',user?.id || '',user?.type || '',!!user?.readOnly,password.name,password.id]};
  };
  const put = (element, value) => {
    // An isolated world writes the native value, so a framework still sees a
    // change when the event arrives.
    element.focus();
    element.value = value;
    element.dispatchEvent(new InputEvent('input', {bubbles:true,composed:true,inputType:'insertReplacementText',data:value}));
    element.dispatchEvent(new Event('change', {bubbles:true}));
  };
  const alerts = () => all('[role=alert],[aria-live=assertive]').filter(a => shown(a) && a.textContent.trim() &&
    a.getBoundingClientRect().height > 4 && a.getBoundingClientRect().width > 4).length;
  const rejected = entry => [entry.user, entry.password].some(f => f?.getAttribute('aria-invalid') === 'true');
  if (expected?.op === 'outcome') {
    // Read the result of a delivered login. Only a closed state leaves the page.
    const entry = inspect(true);
    if (['verification','new_password'].includes(entry)) return 'verification';
    if (['loading','not_focused','multiple'].includes(entry)) return 'pending';
    // A page is never signed in while it still shows a password field.
    if (typeof entry === 'string') return all('input[type=password]').some(visible) ? 'pending' : 'gone';
    if (!entry.password) return 'restarted';
    if (expected.before && (alerts() > expected.before.alerts || rejected(entry) && !expected.before.rejected)) return 'declined';
    return entry.password.value ? 'pending' : 'empty';
  }
  if (expected?.op === 'clear') {
    // Never leave an unused login in the page for the bot.
    const entry = inspect(true);
    for (const field of all('input[type=password]').filter(f => f.value)) put(field, '');
    if (entry.user && !entry.user.readOnly && entry.user.value) put(entry.user, '');
    return true;
  }
  const entry = inspect();
  if (typeof entry === 'string') return login ? false : entry;
  if (expected === 'site-icon' && !login) {
    // Only display a small raster image. Never return a guest URL, render a
    // site-provided SVG in Kindred, or contact an external favicon service.
    try {
      const link = document.querySelector('link[rel~="icon" i][href]');
      const url = new URL(link?.href || '/favicon.ico',location.origin);
      let blob;
      if (url.protocol === 'data:' && /^data:image\/png;base64,/i.test(url.href) && url.href.length < 12000) {
        blob = await (await fetch(url.href)).blob();
      } else {
        if (url.origin !== location.origin || url.username || url.password) return null;
        // Arbitrary link paths must already be cached. The only network
        // fallback is the conventional, fixed favicon path without cookies.
        const response = await fetch(url.href,{
          mode:'same-origin',credentials:'omit',redirect:'error',referrerPolicy:'no-referrer',
          cache:url.pathname === '/favicon.ico' && !url.search ? 'force-cache' : 'only-if-cached',
          signal:AbortSignal.timeout(350)
        });
        if (!response.ok || !/^image\/(?:png|webp|x-icon|vnd.microsoft.icon|jpeg)\b/i.test(response.headers.get('content-type')||''))return null;
        const size=Number(response.headers.get('content-length'));
        if (!size || size>131072) return null;
        blob=await response.blob();
      }
      if (blob.size>131072) return null;
      const bitmap=await createImageBitmap(blob,{resizeWidth:32,resizeHeight:32});
      const canvas=document.createElement('canvas');canvas.width=canvas.height=32;
      canvas.getContext('2d').drawImage(bitmap,0,0);bitmap.close();
      return canvas.toDataURL('image/png');
    } catch { return null; }
  }
  if (!login) return entry.signature;
  if (JSON.stringify(entry.signature) !== JSON.stringify(expected)) return false;
  const {form, user, password, submit} = entry;
  if (!!user !== !!login.username || (password && !login.password)) return false;
  // Refuse to silently switch an account already selected in the browser.
  const same = (a, b) => a.trim().toLowerCase() === b.trim().toLowerCase();
  if (user && user.value && !same(user.value, login.username)) return false;
  if (login.expected_account && !user) {
    const fields = form ? [...nativeForm(form, 'elements')] : all('input');
    if (fields.some(f => f instanceof HTMLInputElement && f.value &&
        (f.autocomplete === 'username' || /^(email|username|login)$/i.test(f.name)) &&
        !same(f.value, login.expected_account))) return false;
  }
  if (entry.signature[2] === 'docmost') {
    // The browser accepts normal site cookies. Never read or relay them.
    // A failed, redirected or unrecognized response leaves the bot paused.
    const valid = (control,value) => {
      const copy=control.cloneNode(false);
      try { copy.value=value; return copy.value===value && copy.validity.valid; }
      finally { copy.value=''; }
    };
    if (!valid(user,login.username) || !valid(password,login.password)) return false;
    const page=location.href;
    try {
      const response=await fetch(location.origin+'/api/auth/login',{
        method:'POST',mode:'same-origin',credentials:'same-origin',redirect:'error',
        cache:'no-store',headers:{'Content-Type':'application/json'},
        body:JSON.stringify({email:login.username,password:login.password}),
        signal:AbortSignal.timeout(7000)
      });
      if (response.status === 401) return 'declined';
      if (response.status !== 200 || response.redirected) return false;
      const text=await response.text();
      if (document !== this || location.href !== page || !document.hasFocus()) return false;
      if (text) {
        const result=JSON.parse(text);
        if (result?.success !== true || result.status !== 200) return false;
        if (result.data?.userHasMfa === true || result.data?.requiresMfaSetup === true) {
          const path=result.data.userHasMfa ? '/login/mfa' : '/login/mfa/setup';
          location.replace(location.origin+path+location.search);
          return 'verification';
        }
        if (result.data != null) return false;
      }
      // Let the site's normal signed-in redirect finish the original flow.
      location.reload();
      return true;
    } catch { return false; }
  }
  const settle = ms => new Promise(resolve => setTimeout(resolve, ms));
  const fits = (field, value) => field.maxLength < 0 || value.length <= field.maxLength;
  if (user && !fits(user, login.username) || password && !fits(password, login.password)) return false;
  // Pages may replace a field as it changes. Always continue with the current
  // one, and only while it is still the form that was approved.
  const current = () => {
    const now = inspect(true);
    return typeof now === 'object' && JSON.stringify(now.signature) === JSON.stringify(expected) ? now : null;
  };
  const previous = user?.value;
  let sent = false;
  const undo = () => {
    for (const field of all('input[type=password]')) if (login.password && field.value === login.password) put(field, '');
    const now = inspect(true);
    if (now?.user && !now.user.readOnly && now.user.value === login.username && previous !== login.username) put(now.user, previous);
  };
  // If no script takes the submission, the browser would send it as declared.
  // Allow only a POST back to this site, never a password in an address.
  const guard = event => {
    if (event.defaultPrevented) return;
    const from = event.target, by = event.submitter;
    if (![...nativeForm(from, 'elements')].some(f => f.type === 'password' && f.value === login.password)) return;
    const method = by?.hasAttribute('formmethod') ? by.formMethod : nativeForm(from, 'method');
    const to = new URL(by?.hasAttribute('formaction') ? by.formAction : nativeForm(from, 'action'));
    if (method !== 'post' || to.origin !== location.origin) event.preventDefault();
  };
  try {
    if (user && !user.readOnly && !same(user.value, login.username)) {
      put(user, login.username);
      await settle(60);
    }
    let now = current();
    if (!now || now.user && !same(now.user.value, login.username)) return false;
    if (now.password) {
      put(now.password, login.password);
      await settle(60);
      now = current();
      if (!now || now.password.value !== login.password || !now.password.validity.valid) return false;
    }
    if (now.user && (!same(now.user.value, login.username) || !now.user.validity.valid)) return false;
    // Many pages enable their button only once the fields are complete.
    for (let wait = 0; now?.submit && inert(now.submit) && wait < 30; wait++) {
      await settle(100);
      now = current();
    }
    if (!now || now.submit && inert(now.submit) ||
        now.password && now.password.value !== login.password) return false;
    window.addEventListener('submit', guard);
    // A lost connection must not leave the password behind either.
    if (now.password) setTimeout(undo, 25000);
    const before = {alerts:alerts(),rejected:rejected(now)};
    sent = true;
    if (now.submit) now.submit.click();
    else HTMLFormElement.prototype.requestSubmit.call(now.form);
    return before;
  } finally {
    if (!sent) undo();
  }
}
