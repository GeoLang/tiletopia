import { element, labelled } from '../dom.js';

const PASSWORD_CHARACTERS = 8;

export function emailField() {
  return element('input', { className: 'input', type: 'email', required: true, autocomplete: 'username' });
}

export function passwordField({ isNew = false } = {}) {
  return element('input', {
    className: 'input',
    type: 'password',
    required: true,
    autocomplete: isNew ? 'new-password' : 'current-password',
    minLength: isNew ? PASSWORD_CHARACTERS : undefined,
  });
}

export function passwordProblem(error) {
  return error.status === 401 ? 'That password is not right.' : error.message;
}

export function form({ fields, submitLabel, submit, describeProblem = (error) => error.message, extra = [] }) {
  const problem = element('p', { className: 'problem', role: 'alert' });
  const send = element('button', { className: 'button primary' }, [submitLabel]);
  return element('form', {
    on: {
      submit: async (event) => {
        event.preventDefault();
        problem.textContent = '';
        send.disabled = true;
        try {
          await submit();
        } catch (error) {
          problem.textContent = describeProblem(error);
        } finally {
          send.disabled = false;
        }
      },
    },
  }, [
    ...fields.map(([label, control]) => labelled(label, control)),
    problem,
    element('div', { className: 'button-row' }, [send, ...extra]),
  ]);
}
