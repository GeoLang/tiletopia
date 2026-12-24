import { apiJson } from './api.js';
import { copyField } from './copy-field.js';
import { button, element, formatBytes, formatDate, labelled, openDialog, table } from './dom.js';
import { form } from './account/form.js';

const TOKENS_URL = '/v2/tokens';
const MOST_LISTED = 100;
const USAGE_DAYS = 30;
const SCOPES = [
  ['assets:read', 'Load assets and their tiles'],
  ['assets:list', 'List assets'],
  ['assets:limited-list', 'List only the chosen assets'],
  ['assets:write', 'Upload, change and delete assets'],
  ['geocode', 'Search places and coordinate systems'],
  ['labels:read', 'Read labels'],
  ['labels:write', 'Change labels'],
  ['profile:read', 'Read the profile'],
  ['tokens:read', 'List tokens'],
  ['tokens:write', 'Make and change tokens'],
  ['archives:read', 'Download archives'],
  ['archives:write', 'Make and delete archives'],
  ['exports:read', 'Read exports'],
  ['exports:write', 'Export assets'],
  ['catalog:read', 'Read the catalog, STAC and COGs'],
  ['elevation:read', 'Read elevations'],
  ['analysis:run', 'Run analyses'],
  ['renders:read', 'Download maps and rendered analyses'],
];

function checkbox(label, checked) {
  const control = element('input', { type: 'checkbox', checked });
  return { control, node: element('label', { className: 'check' }, [control, label]) };
}

function showValue(token) {
  openDialog('Token value', [
    element('p', {}, ['Copy it now. It is not shown again.']),
    copyField('Token', token),
  ]);
}

function assetPicker(assets, chosenIds) {
  const chosen = new Set(chosenIds);
  const results = element('div', { className: 'asset-choices' });
  const search = element('input', { className: 'input', type: 'search', on: { input: () => show() } });
  const show = () => {
    const words = search.value.trim().toLowerCase();
    results.replaceChildren(...assets.filter(({ name }) => name.toLowerCase().includes(words)).map(({ id, name }) => {
      const { control, node } = checkbox(`${name}, id ${id}`, chosen.has(id));
      control.addEventListener('change', () => { if (control.checked) chosen.add(id); else chosen.delete(id); });
      return node;
    }));
  };
  show();
  return { chosen, node: element('div', {}, [labelled('Search assets', search), results]) };
}

function openTokenDialog({ token, assets, onSaved }) {
  const name = element('input', { className: 'input', required: true, maxLength: 200, value: token?.name ?? '' });
  const scopes = SCOPES.map(([scope, label]) => ({ scope, ...checkbox(label, token ? token.scopes.includes(scope) : scope === 'assets:read') }));
  const picker = assetPicker(assets, token?.assetIds ?? []);
  const limited = checkbox('Only chosen assets', Boolean(token?.assetIds));
  const showPicker = () => { picker.node.hidden = !limited.control.checked; };
  limited.control.addEventListener('change', showPicker);
  showPicker();
  const urls = element('textarea', { className: 'input', rows: 3, value: (token?.allowedUrls ?? []).join('\n') });
  const ends = element('input', { className: 'input', type: 'date', value: token?.expiration?.slice(0, 10) ?? '' });

  const save = async () => {
    const chosenScopes = scopes.filter(({ control }) => control.checked).map(({ scope }) => scope);
    if (!chosenScopes.length) throw new Error('Choose what the token may do.');
    if (limited.control.checked && !picker.chosen.size) throw new Error('Choose at least one asset.');
    const allowedUrls = urls.value.split('\n').map((line) => line.trim()).filter(Boolean);
    const sameEnd = token?.expiration?.slice(0, 10) === ends.value;
    const body = {
      name: name.value,
      scopes: chosenScopes,
      assetIds: limited.control.checked ? [...picker.chosen].sort((a, b) => a - b) : null,
      allowedUrls: allowedUrls.length ? allowedUrls : null,
      expiration: sameEnd ? token.expiration : (ends.value && `${ends.value}T23:59:59Z`) || null,
    };
    const saved = await apiJson(token ? `${TOKENS_URL}/${token.id}` : TOKENS_URL, { method: token ? 'PATCH' : 'POST', body });
    dialog.close();
    if (saved?.token) showValue(saved.token);
    await onSaved();
  };
  const dialog = openDialog(token ? 'Change token' : 'New token', [
    labelled('Name', name),
    element('fieldset', {}, [element('legend', {}, ['The token may']), ...scopes.map(({ node }) => node)]),
    limited.node,
    picker.node,
    labelled('Allowed pages, one address a line. Empty allows every page', urls),
    labelled('Last day it works (UTC). Empty never ends', ends),
    ...(token ? [element('p', { className: 'hint' }, ['Changing the assets, the allowed pages or the last day makes a new value and ends the old one.'])] : []),
    form({ fields: [], submitLabel: 'Save', submit: save }),
  ]);
  name.focus();
}

function openUsageDialog(token, usage) {
  const days = [...usage.days].sort((a, b) => b.date.localeCompare(a.date));
  openDialog(`Use of ${token.name}`, [
    days.length
      ? table('Use per day', ['Day (UTC)', 'Requests', 'Sent'], days.map((day) => [day.date, day.requests.toLocaleString(), formatBytes(day.bytes)]))
      : element('p', { className: 'hint' }, [`No requests in the last ${USAGE_DAYS} days.`]),
  ]);
}

export async function showTokens(root) {
  const problem = element('p', { className: 'problem', role: 'alert' });
  const refresh = () => showTokens(root);
  const [{ items: tokens }, usage, { items: assets }] = await Promise.all([
    apiJson(`${TOKENS_URL}?limit=${MOST_LISTED}`),
    apiJson(`/api/v1/token-usage?days=${USAGE_DAYS}`),
    apiJson(`/v1/assets?limit=${MOST_LISTED}&sortBy=NAME&sortOrder=ASC`),
  ]);
  const usageOf = new Map(usage.tokens.map((entry) => [entry.id, entry]));
  const attempt = async (change) => {
    try {
      const answer = await change();
      if (answer?.token) showValue(answer.token);
      await refresh();
    } catch (error) {
      problem.textContent = error.message;
    }
  };
  const rows = tokens.map((token) => {
    const used = usageOf.get(token.id) ?? { requests: 0, bytes: 0, days: [] };
    const url = `${TOKENS_URL}/${token.id}`;
    const small = (label, onClick) => button(label, onClick, { className: 'button small', 'aria-label': `${label} ${token.name}` });
    return [
      token.name,
      token.scopes.join(', '),
      token.assetIds ? `${token.assetIds.length} chosen` : 'All of yours',
      token.expiration ? formatDate(token.expiration) : 'Never',
      `${used.requests.toLocaleString()} ${used.requests === 1 ? 'request' : 'requests'}, ${formatBytes(used.bytes)}`,
      element('div', { className: 'button-row' }, [
        small('Use', () => openUsageDialog(token, used)),
        ...(token.isDefault ? [] : [small('Change', () => openTokenDialog({ token, assets, onSaved: refresh }))]),
        small('New value', () => {
          if (window.confirm(`Make a new value for "${token.name}"? The old one stops working.`)) {
            attempt(() => apiJson(url, { method: 'PATCH', body: { regenerate: true } }));
          }
        }),
        ...(token.isDefault ? [] : [small('Delete', () => {
          if (window.confirm(`Delete the token "${token.name}"?`)) attempt(() => apiJson(url, { method: 'DELETE' }));
        })]),
      ]),
    ];
  });
  root.replaceChildren(element('div', { className: 'feature-panel wide' }, [
    element('div', { className: 'page-heading' }, [
      element('h2', {}, ['Access tokens']),
      button('New token', () => openTokenDialog({ assets, onSaved: refresh }), { className: 'button primary' }),
    ]),
    element('p', { className: 'hint' }, ['Apps such as CesiumJS load your assets with a token. Anyone who sees a page can copy its token, so allow only what the page needs.']),
    problem,
    table('Access tokens', ['Name', 'May', 'Assets', 'Ends', `Last ${USAGE_DAYS} days`, ''], rows),
  ]));
}
