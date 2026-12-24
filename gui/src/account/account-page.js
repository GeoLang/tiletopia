import { apiJson, forgetToken, LOGGED_OUT_EVENT, storeToken } from '../api.js';
import { button, element, formatDate } from '../dom.js';
import { form, passwordField, passwordProblem } from './form.js';
import { CONNECT, startSingleSignOn } from './single-sign-on.js';

export async function logOut({ everywhere = false } = {}) {
  try {
    await apiJson(`/api/v1/auth/${everywhere ? 'logout-all' : 'logout'}`, { method: 'POST' });
  } finally {
    forgetToken();
    window.dispatchEvent(new Event(LOGGED_OUT_EVENT));
  }
}

function passwordSection() {
  const current = passwordField();
  const next = passwordField({ isNew: true });
  const status = element('span', { className: 'save-status', role: 'status' });
  return element('section', {}, [
    element('h3', { className: 'section-title' }, ['Password']),
    form({
      fields: [['Current password', current], ['New password, 8 characters or more', next]],
      submitLabel: 'Change password',
      submit: async () => {
        const { token } = await apiJson('/api/v1/auth/password/change', {
          method: 'POST', body: { current_password: current.value, new_password: next.value }, keepsToken: true,
        });
        current.value = '';
        next.value = '';
        status.textContent = 'Changed. Every other session is logged out.';
        storeToken(token);
      },
      describeProblem: passwordProblem,
      extra: [status],
    }),
  ]);
}

function signOnSection(account, provider) {
  return element('section', {}, [
    element('h3', { className: 'section-title' }, ['Single sign-on']),
    account.has_single_sign_on
      ? element('p', {}, [`This account is connected to ${provider.name}.`])
      : button(`Connect ${provider.name}`, () => startSingleSignOn(provider.start, CONNECT)),
  ]);
}

export async function showAccount(root) {
  const [account, methods] = await Promise.all([apiJson('/api/v1/users/me'), apiJson('/api/v1/auth/methods')]);
  const { organization } = account;
  root.replaceChildren(element('div', { className: 'feature-panel' }, [
    element('h2', {}, ['Account']),
    element('dl', { className: 'facts' }, [
      ['Name', account.name],
      ['Email', account.email],
      ['Role', account.role],
      ['Last login', formatDate(account.last_login)],
    ].flatMap(([name, value]) => [element('dt', {}, [name]), element('dd', {}, [value])])),
    ...(organization ? [element('p', {}, [
      'Organization: ', element('a', { href: `#/organization/${organization.id}` }, [organization.name]), `, ${organization.role}`,
    ])] : []),
    ...(methods.password && account.has_password ? [passwordSection()] : []),
    ...(methods.single_sign_on && (account.has_password || account.has_single_sign_on)
      ? [signOnSection(account, methods.single_sign_on)]
      : []),
    element('section', {}, [
      element('h3', { className: 'section-title' }, ['Sessions']),
      element('div', { className: 'button-row' }, [
        button('Log out here', () => logOut()),
        button('Log out everywhere', () => logOut({ everywhere: true })),
      ]),
    ]),
  ]));
}
