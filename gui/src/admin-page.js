import { apiJson, signedInClaims } from './api.js';
import { form } from './account/form.js';
import { copyField } from './copy-field.js';
import { button, element, formatBytes, formatDate, openDialog, select, table } from './dom.js';

const ROLES = [['viewer', 'Viewer'], ['editor', 'Editor'], ['admin', 'Admin']];

function metric(label, value) {
  return element('div', { className: 'metric-card' }, [
    element('div', { className: 'label' }, [label]), element('div', { className: 'value' }, [String(value)]),
  ]);
}

function ownerName({ email, owner_id: ownerId }) {
  return email ?? ownerId ?? 'No owner';
}

function storageSection({ owners, largest_assets: assets }) {
  return [
    element('h3', { className: 'section-title' }, ['Storage by user']),
    table('Storage by user', ['User', 'Assets', 'Size'], owners.map((owner) => [
      ownerName(owner), String(owner.asset_count), formatBytes(owner.size_bytes),
    ])),
    element('h3', { className: 'section-title' }, ['Storage by asset']),
    table('Storage by asset', ['Asset', 'Type', 'User', 'Size'], assets.map((asset) => [
      element('a', { href: `#/assets/${asset.id}` }, [asset.name]), asset.asset_type, ownerName(asset), formatBytes(asset.size_bytes),
    ])),
  ];
}

function openOrganizationDialog(user, organizations, onSaved) {
  const organization = select(
    [['', 'None'], ...organizations.map(({ id, name }) => [id, name])], user.org_id ?? '', () => {},
  );
  const role = select([['member', 'Member'], ['owner', 'Owner']], 'member', () => {});
  const dialog = openDialog(`Organization of ${user.email}`, [form({
    fields: [['Organization', organization], ['Role in it', role]],
    submitLabel: 'Save',
    submit: async () => {
      await apiJson(`/api/v1/admin/users/${user.id}/org`, {
        method: 'PUT', body: { org_id: organization.value || null, org_role: role.value },
      });
      dialog.close();
      await onSaved();
    },
  })]);
}

function organizationsSection(organizations, refresh) {
  const name = element('input', { className: 'input', required: true, maxLength: 200 });
  return [
    element('h3', { className: 'section-title' }, ['Organizations']),
    ...(organizations.length ? [table('Organizations', ['Name', 'Made'], organizations.map((organization) => [
      element('a', { href: `#/organization/${organization.id}` }, [organization.name]), formatDate(organization.created_at),
    ]))] : []),
    form({
      fields: [['Name of a new organization', name]],
      submitLabel: 'Add organization',
      submit: async () => {
        await apiJson('/api/v1/orgs', { method: 'POST', body: { name: name.value } });
        await refresh();
      },
    }),
  ];
}

function usersSection({ users, organizations, claims, refresh }) {
  const problem = element('p', { className: 'problem', role: 'alert' });
  const attempt = async (change) => {
    try {
      await change();
      await refresh();
    } catch (error) {
      problem.textContent = error.message;
    }
  };
  const rows = users.map((user) => {
    const isSelf = user.id === claims.sub;
    const small = (label, onClick, properties = {}) => button(label, onClick, {
      className: 'button small', 'aria-label': `${label}, ${user.email}`, ...properties,
    });
    const url = `/api/v1/admin/users/${user.id}`;
    return [
      user.name,
      user.email,
      select(ROLES, user.role, (role) => attempt(() => apiJson(`${url}/role`, { method: 'PUT', body: { role } })), {
        disabled: isSelf, 'aria-label': `Role of ${user.email}`,
      }),
      formatDate(user.last_login) || 'Never',
      organizations.find(({ id }) => id === user.org_id)?.name ?? '',
      element('div', { className: 'button-row' }, [
        small('Organization', () => openOrganizationDialog(user, organizations, refresh)),
        small('Password link', () => attempt(async () => {
          const { url: link, token } = await apiJson(`${url}/password-link`, { method: 'POST' });
          openDialog(`Password link for ${user.email}`, [
            copyField(link ? 'Link' : 'Token', link ?? token),
            element('p', { className: 'hint' }, ['It is shown once, works once, and ends after 24 hours.']),
          ]);
        })),
        small('Delete', () => {
          if (window.confirm(`Delete the account ${user.email}?`)) attempt(() => apiJson(url, { method: 'DELETE' }));
        }, { disabled: isSelf }),
      ]),
    ];
  });
  return [
    element('h3', { className: 'section-title' }, ['Users']),
    problem,
    table('Users', ['Name', 'Email', 'Role', 'Last login', 'Organization', ''], rows),
    element('p', { className: 'hint' }, ['A lower role applies at once. A higher one applies the next time the user logs in.']),
  ];
}

function auditSection(entries) {
  return [
    element('h3', { className: 'section-title' }, [`Last ${entries.length} changes`]),
    table('Changes', ['Time', 'User', 'Action', 'Resource'], entries.map((entry) => [
      formatDate(entry.timestamp), entry.user_id, entry.action, `${entry.resource_type} ${entry.resource_id}`,
    ])),
  ];
}

export async function showAdmin(root) {
  const claims = signedInClaims();
  if (claims?.role !== 'admin') {
    root.replaceChildren(element('div', { className: 'feature-panel' }, [
      element('h2', {}, ['Admin']), element('p', {}, ['Log in with an admin account to see this page.']),
    ]));
    return;
  }
  const [stats, health, storage, users, audit, organizations] = await Promise.all([
    apiJson('/api/v1/admin/stats'),
    apiJson('/api/v1/admin/health'),
    apiJson('/api/v1/admin/storage'),
    apiJson('/api/v1/admin/users'),
    apiJson('/api/v1/audit'),
    apiJson('/api/v1/orgs'),
  ]);
  root.replaceChildren(element('div', { className: 'feature-panel wide' }, [
    element('h2', {}, ['Admin']),
    element('div', { className: 'card-grid' }, [
      metric('Assets', stats.total_assets),
      metric('Users', stats.total_users),
      metric('Storage', formatBytes(stats.total_storage_bytes)),
      metric('Running jobs', stats.active_jobs),
      metric('Server version', health.version),
      metric('Uptime, hours', (health.uptime_seconds / 3600).toFixed(1)),
    ]),
    ...usersSection({ users, organizations, claims, refresh: () => showAdmin(root) }),
    ...organizationsSection(organizations, () => showAdmin(root)),
    ...storageSection(storage),
    ...auditSection(audit),
  ]));
}
