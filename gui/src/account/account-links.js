import { apiJson, storedToken } from '../api.js';
import { button, element, openDialog } from '../dom.js';
import { form, passwordField, passwordProblem } from './form.js';
import { openSignInDialog } from './sign-in-dialog.js';
import { CONNECT, connectIdentity, exchangeCode, takeStartedSignOn } from './single-sign-on.js';

const INVITATION_KEY = 'tiletopia-invitation';
const LINK_PARAMETERS = ['sso_code', 'sso_error', 'password_reset', 'invitation'];
const PROVIDER_REFUSALS = {
  access_denied: 'The sign-on was cancelled.',
  provider_error: 'The sign-on provider answered with an error. Try again.',
};

function openNotice(title, text) {
  openDialog(title, [element('p', {}, [text])]);
}

export function accountLink(hash) {
  const parameters = new URLSearchParams(hash.replace(/^#/, ''));
  const name = LINK_PARAMETERS.find((parameter) => parameters.has(parameter));
  return name && { name, value: parameters.get(name) };
}

function openConnectDialog(code, verifier) {
  const password = passwordField();
  const dialog = openDialog('Connect single sign-on', [form({
    fields: [['Your password on this server', password]],
    submitLabel: 'Connect',
    submit: async () => {
      await connectIdentity({ code, verifier, password: password.value });
      dialog.close();
      openNotice('Connected', 'You can log in with single sign-on from now on.');
      window.dispatchEvent(new HashChangeEvent('hashchange'));
    },
    describeProblem: passwordProblem,
  })]);
}

async function finishSignOn(code) {
  const started = takeStartedSignOn();
  if (!started) {
    await openSignInDialog({ notice: 'This sign-on was started in another window. Start it again here.' });
    return;
  }
  if (started.purpose === CONNECT) {
    openConnectDialog(code, started.verifier);
    return;
  }
  try {
    await exchangeCode(code, started.verifier);
  } catch (error) {
    const notice = error.code === 'account_exists'
      ? 'An account with this email exists. Log in with its password, then connect single sign-on on the account page.'
      : error.message;
    await openSignInDialog({ notice });
  }
}

function openPasswordResetDialog(token) {
  const password = passwordField({ isNew: true });
  const dialog = openDialog('New password', [form({
    fields: [['New password, 8 characters or more', password]],
    submitLabel: 'Save password',
    submit: async () => {
      await apiJson('/api/v1/auth/password/reset', { method: 'POST', body: { token, password: password.value } });
      dialog.close();
      await openSignInDialog({ notice: 'Your password is changed. Log in with the new one.' });
    },
  })]);
}

async function openInvitation(token) {
  const call = (step) => apiJson(`/api/v1/orgs/invitations/${step}`, { method: 'POST', body: { token } });
  try {
    const invitation = await call('preview');
    const dialog = openDialog(`Join ${invitation.organization_name}`, [
      element('p', {}, [`You are invited as ${invitation.role}.`]),
      element('p', { className: 'hint' }, ['Assets you upload while you are a member stay with the organization when you leave.']),
      form({
        fields: [],
        submitLabel: 'Join',
        submit: async () => {
          await call('accept');
          sessionStorage.removeItem(INVITATION_KEY);
          dialog.close();
          window.location.hash = `#/organization/${invitation.organization_id}`;
        },
        extra: [button('Not now', () => dialog.close())],
      }),
    ]);
  } catch (error) {
    sessionStorage.removeItem(INVITATION_KEY);
    openNotice('Invitation', error.message);
  }
}

export async function openWaitingInvitation() {
  const token = sessionStorage.getItem(INVITATION_KEY);
  if (!token) return;
  if (storedToken()) await openInvitation(token);
  else await openSignInDialog({ notice: 'Log in or create an account to answer the invitation.' });
}

export async function openAccountLink({ name, value }) {
  switch (name) {
    case 'sso_code':
      await finishSignOn(value);
      break;
    case 'sso_error':
      takeStartedSignOn();
      await openSignInDialog({ notice: PROVIDER_REFUSALS[value] ?? PROVIDER_REFUSALS.provider_error });
      break;
    case 'password_reset':
      openPasswordResetDialog(value);
      break;
    default:
      sessionStorage.setItem(INVITATION_KEY, value);
      await openWaitingInvitation();
  }
}
