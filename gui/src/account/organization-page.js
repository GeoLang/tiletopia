import { apiJson, signedInClaims } from '../api.js';
import { button, element, formatDate, labelled, openDialog, select, table } from '../dom.js';
import { copyField } from '../copy-field.js';
import { form } from './form.js';

const ROLES = [['member', 'Member'], ['owner', 'Owner']];

function openRemovalDialog({ member, members, isSelf, remove }) {
  const others = members.filter(({ id }) => id !== member.id);
  const successor = select(others.map(({ id, name, email }) => [id, `${name}, ${email}`]), others[0]?.id, () => {});
  const dialog = openDialog(isSelf ? 'Leave the organization' : `Remove ${member.name}`, [form({
    fields: isSelf ? [] : [['Who gets the assets they uploaded as a member', successor]],
    submitLabel: isSelf ? 'Leave' : 'Remove',
    submit: async () => {
      await remove(isSelf ? null : successor.value);
      dialog.close();
    },
    extra: isSelf ? [element('p', { className: 'hint' }, ['The assets you uploaded as a member go to the oldest owner.'])] : [],
  })]);
}

function membersSection({ url, members, claims, isOwner, refresh, attempt }) {
  const rows = members.map((member) => {
    const isSelf = member.id === claims.sub;
    const memberUrl = `${url}/members/${member.id}`;
    const remove = async (successorId) => {
      await apiJson(successorId ? `${memberUrl}?transfer_to=${successorId}` : memberUrl, { method: 'DELETE' });
      if (isSelf) window.location.hash = '#/account';
      else await refresh();
    };
    const role = isOwner
      ? select(ROLES, member.role, (chosen) => attempt(() => apiJson(`${memberUrl}/role`, { method: 'PUT', body: { role: chosen } })), {
        'aria-label': `Role of ${member.email}`,
      })
      : member.role;
    const canRemove = isSelf || isOwner;
    return [
      member.name,
      member.email,
      role,
      canRemove
        ? button(isSelf ? 'Leave' : 'Remove', () => openRemovalDialog({ member, members, isSelf, remove }), {
          className: 'button small', 'aria-label': isSelf ? 'Leave the organization' : `Remove ${member.email}`,
        })
        : '',
    ];
  });
  return [element('h3', { className: 'section-title' }, ['Members']), table('Members', ['Name', 'Email', 'Role', ''], rows)];
}

function invitationsSection({ url, invitations, refresh, attempt }) {
  const role = select(ROLES, 'member', () => {});
  const link = element('div');
  const invite = form({
    fields: [['Role', role]],
    submitLabel: 'Make invitation link',
    submit: async () => {
      const made = await apiJson(`${url}/invitations`, { method: 'POST', body: { role: role.value } });
      link.replaceChildren(
        copyField(made.url ? 'Invitation link' : 'Invitation token', made.url ?? made.token),
        element('p', { className: 'hint' }, ['It is shown once, works once, and ends after 7 days.']),
      );
      await refresh({ keeps: link });
    },
  });
  const rows = invitations.map((invitation) => [
    invitation.role,
    formatDate(invitation.created_at),
    formatDate(invitation.expires_at),
    button('Withdraw', () => attempt(() => apiJson(`${url}/invitations/${invitation.id}`, { method: 'DELETE' })), {
      className: 'button small',
    }),
  ]);
  return [
    element('h3', { className: 'section-title' }, ['Invitations']),
    ...(rows.length ? [table('Open invitations', ['Role', 'Made', 'Ends', ''], rows)] : []),
    invite,
    link,
  ];
}

function settingsSection({ url, organization, refresh }) {
  const name = element('input', { className: 'input', value: organization.name, required: true, maxLength: 200 });
  const required = element('input', { type: 'checkbox', checked: organization.sso_required });
  return [
    element('h3', { className: 'section-title' }, ['Settings']),
    labelled('Name', name),
    element('label', { className: 'check' }, [required, 'Members have to use single sign-on']),
    form({
      fields: [],
      submitLabel: 'Save',
      submit: async () => {
        await apiJson(url, { method: 'PATCH', body: { name: name.value, sso_required: required.checked } });
        await refresh();
      },
    }),
  ];
}

export async function showOrganization(root, organizationId) {
  const url = `/api/v1/orgs/${organizationId}`;
  const claims = signedInClaims();
  const problem = element('p', { className: 'problem', role: 'alert' });
  const refresh = async ({ keeps } = {}) => {
    const [organization, members] = await Promise.all([apiJson(url), apiJson(`${url}/members`)]);
    const isOwner = claims.role === 'admin' || members.find(({ id }) => id === claims.sub)?.role === 'owner';
    const invitations = isOwner ? await apiJson(`${url}/invitations`) : [];
    const attempt = async (change) => {
      problem.textContent = '';
      try {
        await change();
      } catch (error) {
        problem.textContent = error.message;
      }
      await refresh();
    };
    root.replaceChildren(element('div', { className: 'feature-panel wide' }, [
      element('h2', {}, [organization.name]),
      problem,
      ...membersSection({ url, members, claims, isOwner, refresh, attempt }),
      ...(isOwner ? invitationsSection({ url, invitations, refresh, attempt }) : []),
      ...(isOwner ? settingsSection({ url, organization, refresh }) : []),
    ]));
    if (keeps) root.querySelector('.feature-panel').insertBefore(keeps, problem.nextSibling);
  };
  await refresh();
}
