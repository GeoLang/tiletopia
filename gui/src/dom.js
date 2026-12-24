export function element(tagName, properties = {}, children = []) {
  const { on = {}, ...attributes } = properties;
  const node = document.createElement(tagName);
  for (const [name, value] of Object.entries(attributes)) {
    if (value === undefined || value === false) continue;
    if (name in node && !name.startsWith('aria-')) node[name] = value;
    else node.setAttribute(name, value === true ? '' : value);
  }
  for (const [type, listener] of Object.entries(on)) node.addEventListener(type, listener);
  node.append(...children);
  return node;
}

export function button(label, onClick, properties = {}) {
  return element('button', { type: 'button', className: 'button', on: { click: onClick }, ...properties }, [label]);
}

export function labelled(label, control) {
  return element('label', { className: 'field' }, [element('span', {}, [label]), control]);
}

export function select(options, value, onChange, properties = {}) {
  const control = element(
    'select',
    { className: 'input', on: { change: () => onChange(control.value) }, ...properties },
    options.map(([optionValue, label]) => element('option', { value: optionValue }, [label])),
  );
  control.value = value;
  return control;
}

export function openDialog(title, content, { onClose } = {}) {
  const heading = element('h2', { id: 'dialog-title' }, [title]);
  const dialog = element('dialog', { className: 'dialog', 'aria-labelledby': 'dialog-title' }, [
    element('header', {}, [heading, button('Close', () => dialog.close())]),
    ...content,
  ]);
  dialog.addEventListener('close', () => {
    dialog.remove();
    onClose?.();
  });
  document.body.append(dialog);
  dialog.showModal();
  return dialog;
}

export function formatBytes(bytes) {
  if (!bytes) return '0 B';
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  const power = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1);
  return `${(bytes / 1024 ** power).toFixed(power === 0 ? 0 : 1)} ${units[power]}`;
}

export function formatDate(timestamp) {
  return timestamp ? new Date(timestamp).toLocaleString() : '';
}

export function table(caption, headings, rows) {
  return element('div', { className: 'table-scroll', tabIndex: 0, role: 'region', 'aria-label': caption }, [
    element('table', { className: 'data-table' }, [
      element('thead', {}, [element('tr', {}, headings.map((heading) => element('th', { scope: 'col' }, [heading])))]),
      element('tbody', {}, rows.map((cells) => element('tr', {}, cells.map((cell) => element('td', {}, [cell]))))),
    ]),
  ]);
}
