import { button, element, labelled } from './dom.js';

export function copyField(label, text, tagName = 'input') {
  const field = element(tagName, { className: 'input', readOnly: true, value: text, on: { focus: () => field.select() } });
  const copy = button('Copy', async () => {
    field.select();
    await navigator.clipboard.writeText(field.value);
    copy.textContent = 'Copied';
  }, { 'aria-label': `Copy ${label.toLowerCase()}` });
  return element('div', { className: 'copy-field' }, [labelled(label, field), copy]);
}
