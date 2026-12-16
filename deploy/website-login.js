// Owner-only, invoked with arguments by value in an isolated browser world.
// Never include page content or login data in a returned receipt.
async function websiteLogin(expected, login) {
  const inspect = () => {
    if (document !== this || !isSecureContext || location.protocol !== 'https:' || window !== top ||
        new URL(location.href).username || new URL(location.href).password) return 'unsupported';
    if (!document.hasFocus() || document.visibilityState !== 'visible') return 'not_focused';
    if (document.readyState === 'loading') return 'loading';
    const visible = element => element.isConnected && !element.matches(':disabled') &&
      !element.closest('[inert]') && element.getClientRects().length > 0 &&
      element.checkVisibility({checkOpacity:true,checkVisibilityCSS:true});
    const hints = field => (field.getAttribute('autocomplete') || '').toLowerCase().split(/\s+/);
    const purpose = field => (field.name + ' ' + field.id).replace(/([a-z])([A-Z])/g, '$1 $2').toLowerCase();
    const verification = f => hints(f).some(h => ['one-time-code','cc-csc','cc-number'].includes(h)) ||
      /(?:^|[^a-z])(?:otp|totp|mfa|2fa|pin|cvv|cvc|passcode|security.?code|verification.?code)(?:$|[^a-z])/.test(purpose(f));
    const newPassword = f => hints(f).includes('new-password') ||
      /(?:new|confirm|repeat|reset).?(?:pass|pwd)|(?:password|pwd).?(?:confirm|repeat)/.test(purpose(f));
    const inputs = [...document.querySelectorAll('input')].filter(visible);
    const passwords = inputs.filter(f => f.type === 'password');
    if (!passwords.length) {
      if (inputs.some(verification)) return 'verification';
      const ids = inputs.filter(f => ['text','email','tel'].includes(f.type) &&
        (f.type === 'email' || hints(f).includes('username') ||
         /(?:user.?name|email|identifier|login)/.test(purpose(f))));
      if (ids.length) {
        // A lone email input might also be a newsletter or reset form. Only
        // advance a positively identified username step on a sign-in route.
        if (document.querySelector('input[type="password"]')) return 'loading';
        const user = ids[0], form = user.form;
        if (ids.length !== 1 || !form || user.readOnly ||
            !/^\/(?:auth\/|accounts?\/)?(?:login|log-in|sign-in|signin)(?:\/(?:identifier|email|username))?\/?$/i.test(location.pathname) ||
            !(hints(user).includes('username') || user.type === 'email')) return 'identifier';
        const property = name => Reflect.get(HTMLFormElement.prototype, name, form);
        const fields = [...property('elements')];
        const buttons = fields.filter(f => f.type === 'submit' && visible(f));
        if (buttons.length !== 1 || fields.some(f => f !== user && visible(f) &&
            (f instanceof HTMLTextAreaElement || f instanceof HTMLSelectElement ||
            (f instanceof HTMLInputElement && !['submit','button','checkbox'].includes(f.type))))) return 'identifier';
        const submit = buttons[0], destination = new URL(property('action'));
        const native = property('method') === 'post' && user.name;
        const scripted = !form.hasAttribute('action') && !form.hasAttribute('method') && hints(user).includes('username');
        if ((!native && !scripted) || destination.origin !== location.origin || destination.username || destination.password ||
            !['','_self'].includes(property('target').toLowerCase()) || document.querySelector('base[target]') ||
            ['formaction','formmethod','formtarget','formnovalidate'].some(a=>submit.hasAttribute(a)) ||
            (user.name && fields.some(f=>f !== user && f.name === user.name)) ||
            /(?:reset|forgot|create|signup|register|subscribe|magic.?link|email.?link)/i.test(submit.textContent+' '+submit.value) ||
            /reset|recover|forgot|signup|register|subscribe|magic.?link/i.test(destination.pathname)) return 'identifier';
        return {form,user,submit,signature:[location.origin,true,'identifier',location.href,destination.href,
          user.name,user.id,user.type,submit.name,submit.value,!!native]};
      }
      if ([...document.querySelectorAll('iframe')].some(visible)) return 'embedded';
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
    if (password.value) return 'filled';
    if (!(form instanceof HTMLFormElement) || password.readOnly) return 'unsupported';
    // Named controls (e.g. a button named "action") can shadow form properties.
    const property = name => Reflect.get(HTMLFormElement.prototype, name, form);
    const fields = [...property('elements')];
    if (fields.filter(f => f.type === 'password').length !== 1) return 'multiple';
    if (fields.some(f => f instanceof HTMLInputElement && (hints(f).includes('one-time-code') ||
        (visible(f) && verification(f))))) return 'verification';
    if (fields.some(f => /new-password/i.test(f.autocomplete))) return 'new_password';
    const users = fields.filter(f => f instanceof HTMLInputElement &&
      ['text','email','tel'].includes(f.type) && visible(f));
    if (users.length > 1) return 'multiple';
    const user = users[0];
    if (user && user.readOnly && !user.value) return 'unsupported';
    const buttons = fields.filter(f => f.type === 'submit' && visible(f));
    if (buttons.length > 1) return 'multiple';
    if (!buttons.length) return fields.some(f => f.type === 'submit' && f.matches(':disabled')) ? 'loading' : 'unsupported';
    const submit = buttons[0];
    if (!['','_self'].includes(property('target').toLowerCase()) || document.querySelector('base[target]')) return 'unsupported';
    // Docmost's React form has no native method/action or field names. Use
    // only its fixed same-origin login route, never a URL supplied by a page.
    if (!form.hasAttribute('action') && !form.hasAttribute('method') &&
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
    if (!password.name || property('method') !== 'post' ||
        (user && (!user.name || user.name === password.name))) return 'unsupported';
    const destination = new URL(property('action'));
    if (destination.origin !== location.origin || destination.username || destination.password ||
        (submit.hasAttribute('formaction') && submit.formAction !== destination.href) ||
        (submit.hasAttribute('formmethod') && submit.formMethod !== 'post') ||
        (submit.hasAttribute('formtarget') && submit.formTarget.toLowerCase() !== '_self') ||
        submit.hasAttribute('formenctype')) return 'unsupported';
    if (fields.some(f => f !== password && f.name === password.name) ||
        (user && fields.some(f => f !== user && f.name === user.name))) return 'multiple';
    const signature = [location.origin, !!user, 'native', location.href, destination.href,
      user?.name || '', password.name, submit.name, submit.value, user?.type || '',
      !!user?.readOnly, property('enctype'), property('noValidate'), submit.formNoValidate];
    return {signature, form, user, password, submit};
  };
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
  if (user && user.value && user.value !== login.username) return false;
  if (login.expected_account && !user) {
    const fields = [...Reflect.get(HTMLFormElement.prototype, 'elements', form)];
    if (fields.some(f => f instanceof HTMLInputElement && f.value &&
        (f.autocomplete === 'username' || /^(email|username|login)$/i.test(f.name)) &&
        f.value !== login.expected_account)) return false;
  }
  const fill = (element, value) => {
    element.value = value;
    element.dispatchEvent(new Event('input', {bubbles:true}));
    element.dispatchEvent(new Event('change', {bubbles:true}));
  };
  const previous = user?.value, required = password?.required;
  let attempted = false, submitted = false;
  const unchanged = () => {
    const current = inspect();
    return current && current.password === password && current.user === user &&
        current.form === form && current.submit === submit &&
        (!user || user.value === login.username) &&
        JSON.stringify(current.signature) === JSON.stringify(expected);
  };
  if (entry.signature[2] === 'identifier') {
    if (login.password || !login.username) return false;
    fill(user,login.username);
    if (!unchanged() || !user.validity.valid) return false;
    HTMLFormElement.prototype.requestSubmit.call(form,submit);
    return true;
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
  // Only arm the native POST after the site's submit handlers have run.
  // A page that consumes the submit itself needs a manual handoff.
  const onSubmit = event => {
    if (event.target !== form || !event.isTrusted || event.defaultPrevented) return;
    if (event.submitter !== submit || !unchanged()) { event.preventDefault(); return; }
    attempted = true;
  };
  const onData = event => {
    if (!attempted || event.target !== form || !event.isTrusted || submitted) return;
    attempted = false;
    const data = event.formData;
    if (!unchanged() || data.get(password.name) !== '' ||
        (user && data.get(user.name) !== login.username)) return;
    data.set(password.name, login.password);
    submitted = true;
  };
  try {
    if (user && !user.readOnly) fill(user, login.username);
    if (!unchanged()) return false;
    // Validate against a detached copy. The live password control stays empty
    // throughout, including during submit listeners and after failed submits.
    const probe = password.cloneNode(false);
    try {
      probe.value = login.password;
      if (probe.value !== login.password || !probe.validity.valid) return false;
    } finally { probe.value = ''; }
    if (required) password.required = false;
    // A native form can opt out of browser validation. Require valid fields
    // even then, without ever populating the live password input.
    if ((Reflect.get(HTMLFormElement.prototype, 'noValidate', form) || submit.formNoValidate) &&
        (!HTMLFormElement.prototype.checkValidity.call(form) || !unchanged())) return false;
    window.addEventListener('submit', onSubmit);
    window.addEventListener('formdata', onData);
    HTMLFormElement.prototype.requestSubmit.call(form, submit);
    return submitted;
  } finally {
    window.removeEventListener('submit', onSubmit);
    window.removeEventListener('formdata', onData);
    if (required) password.required = true;
    if (user && !user.readOnly && !submitted) user.value = previous;
  }
}
