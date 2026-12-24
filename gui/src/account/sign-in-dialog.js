import { apiJson, logIn, startSession } from '../api.js';
import { button, element, openDialog } from '../dom.js';
import { emailField, form, passwordField } from './form.js';
import { SIGN_IN, startSingleSignOn } from './single-sign-on.js';

function signInProblem(error) {
  return error.status === 401 ? 'That email and password do not match an account.' : error.message;
}

export async function openSignInDialog({ notice } = {}) {
  const methods = await apiJson('/api/v1/auth/methods');
  const body = element('div', { className: 'sign-in' });
  const show = (title, ...content) => {
    dialog.querySelector('h2').textContent = title;
    body.replaceChildren(...content);
    body.querySelector('input, button')?.focus();
  };

  const showSignIn = (message = notice) => {
    const email = emailField();
    const password = passwordField();
    const passwordForm = form({
      fields: [['Email', email], ['Password', password]],
      submitLabel: 'Log in',
      submit: async () => {
        await logIn(email.value, password.value);
        dialog.close();
      },
      describeProblem: signInProblem,
      extra: [
        ...(methods.password_reset_email ? [button('Forgot password', () => showForgotten(email.value))] : []),
        ...(methods.signup ? [button('Create account', showSignup)] : []),
      ],
    });
    const provider = methods.single_sign_on;
    show(
      'Log in',
      ...(message ? [element('p', { className: 'hint' }, [message])] : []),
      ...(provider ? [button(`Log in with ${provider.name}`, () => startSingleSignOn(provider.start, SIGN_IN), {
        className: `button${methods.password ? '' : ' primary'}`,
      })] : []),
      ...(methods.password ? [passwordForm] : []),
    );
  };

  const showSignup = () => {
    const name = element('input', { className: 'input', required: true, maxLength: 200, autocomplete: 'name' });
    const email = emailField();
    const password = passwordField({ isNew: true });
    show('Create account', form({
      fields: [['Name', name], ['Email', email], ['Password, 8 characters or more', password]],
      submitLabel: 'Create account',
      submit: async () => {
        const { token } = await apiJson('/api/v1/auth/signup', {
          method: 'POST', body: { name: name.value, email: email.value, password: password.value },
        });
        startSession(token);
        dialog.close();
      },
      extra: [button('Back', () => showSignIn())],
    }));
  };

  const showForgotten = (typedEmail) => {
    const email = emailField();
    email.value = typedEmail;
    show('Forgot password', form({
      fields: [['Email', email]],
      submitLabel: 'Send link',
      submit: async () => {
        await apiJson('/api/v1/auth/password/forgot', { method: 'POST', body: { email: email.value } });
        showSignIn('If the address has an account, a mail with a link is on its way.');
      },
      extra: [button('Back', () => showSignIn())],
    }));
  };

  const dialog = openDialog('Log in', [body]);
  showSignIn();
}
