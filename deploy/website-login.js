// Owner-only, invoked with arguments by value in an isolated browser world.
// Never include page content or login data in a returned receipt.
function websiteLogin(expected, login) {
  const inspect = () => {
    if (document !== this || !isSecureContext || location.protocol !== 'https:' || window !== top ||
        !document.hasFocus() || document.visibilityState !== 'visible' ||
        new URL(location.href).username || new URL(location.href).password) return;
    const visible = element => element.isConnected && !element.matches(':disabled') &&
      !element.closest('[inert]') && element.getClientRects().length > 0 &&
      element.checkVisibility({checkOpacity:true,checkVisibilityCSS:true});
    const passwords = [...document.querySelectorAll('input[type="password"]')].filter(visible);
    if (passwords.length !== 1) return;
    const password = passwords[0], form = password.form;
    if (!(form instanceof HTMLFormElement) || password.readOnly || password.value || !password.name ||
        /new-password|one-time-code/i.test(password.autocomplete)) return;
    // Named controls (e.g. a button named "action") can shadow form properties.
    const property = name => Reflect.get(HTMLFormElement.prototype, name, form);
    const fields = [...property('elements')];
    if (fields.filter(f => f.type === 'password').length !== 1 ||
        fields.some(f => /one-time-code|new-password/i.test(f.autocomplete))) return;
    const users = fields.filter(f => f instanceof HTMLInputElement &&
      ['text','email','tel'].includes(f.type) && visible(f));
    if (users.length > 1) return;
    const user = users[0];
    if (user && (user.readOnly || !user.name || user.name === password.name)) return;
    const buttons = fields.filter(f => f.type === 'submit' && visible(f));
    if (buttons.length !== 1) return;
    const submit = buttons[0];
    if (['formaction','formmethod','formtarget','formnovalidate'].some(a => submit.hasAttribute(a)) ||
        property('method') !== 'post' || !['','_self'].includes(property('target')) ||
        document.querySelector('base[target]') || property('noValidate')) return;
    const destination = new URL(property('action'));
    if (destination.origin !== location.origin || destination.username || destination.password) return;
    if (fields.some(f => f !== password && f.name === password.name) ||
        (user && fields.some(f => f !== user && f.name === user.name))) return;
    const signature = [location.origin, !!user, location.href, destination.href,
      user?.name || '', password.name, submit.name, submit.value];
    return {signature, form, user, password, submit};
  };
  const entry = inspect();
  if (!entry) return false;
  if (!login) return entry.signature;
  if (JSON.stringify(entry.signature) !== JSON.stringify(expected)) return false;
  const {form, user, password, submit} = entry;
  if (!!user !== !!login.username || !login.password) return false;
  // Refuse to silently switch an account already selected in the browser.
  if (user && user.value && user.value !== login.username) return false;
  const fill = (element, value) => {
    element.value = value;
    element.dispatchEvent(new Event('input', {bubbles:true}));
    element.dispatchEvent(new Event('change', {bubbles:true}));
  };
  const previous = user?.value, required = password.required;
  let attempted = false, submitted = false;
  const unchanged = () => {
    const current = inspect();
    return current && current.password === password && current.user === user &&
        current.form === form && current.submit === submit &&
        (!user || user.value === login.username) &&
        JSON.stringify(current.signature) === JSON.stringify(expected);
  };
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
    if (user) fill(user, login.username);
    if (!unchanged()) return false;
    // Validate against a detached copy. The live password control stays empty
    // throughout, including during submit listeners and after failed submits.
    const probe = password.cloneNode(false);
    try {
      probe.value = login.password;
      if (probe.value !== login.password || !probe.validity.valid) return false;
    } finally { probe.value = ''; }
    if (required) password.required = false;
    window.addEventListener('submit', onSubmit);
    window.addEventListener('formdata', onData);
    HTMLFormElement.prototype.requestSubmit.call(form, submit);
    return submitted;
  } finally {
    window.removeEventListener('submit', onSubmit);
    window.removeEventListener('formdata', onData);
    if (required) password.required = true;
    if (user && !submitted) user.value = previous;
  }
}
