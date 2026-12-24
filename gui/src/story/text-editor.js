import { button, element, labelled, openDialog } from '../dom.js';
import { readPastedHtml, readTextBlocks, renderTextBlocks, webLink } from './text-blocks.js';

const FORMATS = [
  ['Heading', 'formatBlock', 'h3'],
  ['Text', 'formatBlock', 'p'],
  ['Bold', 'bold'],
  ['Italic', 'italic'],
  ['List', 'insertUnorderedList'],
  ['Numbers', 'insertOrderedList'],
];

export class TextEditor {
  constructor({ images, onChange, onProblem }) {
    this.images = images;
    this.onChange = onChange;
    this.onProblem = onProblem;
    this.input = element('div', {
      className: 'input text-input',
      contentEditable: 'true',
      role: 'textbox',
      'aria-multiline': 'true',
      'aria-label': 'Text',
      on: {
        input: () => this.changed(),
        paste: (event) => this.paste(event),
        drop: (event) => this.drop(event),
      },
    });
    const formats = FORMATS.map(([label, command, value]) => this.toolButton(label, () => this.format(command, value)));
    this.node = element('div', { className: 'text-editor' }, [
      element('div', { className: 'button-row', role: 'toolbar', 'aria-label': 'Text format' }, [
        ...formats,
        this.toolButton('Link', () => this.openLinkDialog()),
        this.toolButton('Image', () => this.openImageDialog()),
      ]),
      this.input,
    ]);
  }

  // pressing a button takes the selection away from the text unless mousedown is stopped
  toolButton(label, onClick) {
    return button(label, onClick, {
      className: 'button small',
      on: { click: onClick, mousedown: (event) => event.preventDefault() },
    });
  }

  show(blocks) {
    this.input.replaceChildren(renderTextBlocks(blocks, (id) => this.images.url(id)));
  }

  changed() {
    this.onChange(readTextBlocks(this.input));
  }

  format(command, value) {
    this.input.focus();
    document.execCommand('defaultParagraphSeparator', false, 'p');
    document.execCommand(command, false, value);
    this.changed();
  }

  insertBlocks(blocks) {
    const holder = element('div', {}, [renderTextBlocks(blocks, (id) => this.images.url(id))]);
    this.input.focus();
    document.execCommand('insertHTML', false, holder.innerHTML);
    // images inserted as html are copies without the url that is still loading
    this.input.querySelectorAll('img[data-image-id]:not([src])').forEach((image) => {
      this.images.url(image.dataset.imageId).then((url) => { image.src = url; }, () => {});
    });
    this.changed();
  }

  paste(event) {
    event.preventDefault();
    const { clipboardData } = event;
    const image = [...clipboardData.files].find((file) => file.type.startsWith('image/'));
    if (image) {
      this.insertImage(image, '');
      return;
    }
    const html = clipboardData.getData('text/html');
    if (html) this.insertBlocks(readPastedHtml(html));
    else document.execCommand('insertText', false, clipboardData.getData('text/plain'));
  }

  drop(event) {
    event.preventDefault();
    const image = [...event.dataTransfer.files].find((file) => file.type.startsWith('image/'));
    if (image) this.insertImage(image, '');
  }

  async insertImage(file, alt) {
    try {
      const imageId = await this.images.upload(file);
      const image = renderTextBlocks([{ type: 'image', image_id: imageId, alt }], (id) => this.images.url(id));
      const selected = this.selection()?.endContainer;
      const block = [...this.input.childNodes].find((node) => node.contains(selected));
      if (block) block.after(image);
      else this.input.append(image);
      this.changed();
    } catch (error) {
      this.onProblem(`The image was not added: ${error.message}`);
    }
  }

  selection() {
    const selection = document.getSelection();
    const range = selection.rangeCount ? selection.getRangeAt(0) : null;
    return range && this.input.contains(range.commonAncestorContainer) ? range : null;
  }

  restoreSelection(range) {
    this.input.focus();
    if (!range) return;
    const selection = document.getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
  }

  openLinkDialog() {
    const range = this.selection();
    const address = element('input', { className: 'input', type: 'url', placeholder: 'https://' });
    const problem = element('p', { className: 'problem', role: 'alert' });
    const apply = (event) => {
      event.preventDefault();
      const link = webLink(address.value);
      if (!link) {
        problem.textContent = 'Write an address that starts with https://, http:// or mailto:';
        return;
      }
      dialog.close();
      this.restoreSelection(range);
      if (range && !range.collapsed) this.format('createLink', link);
      else this.insertBlocks([{ type: 'paragraph', runs: [{ text: link, link }] }]);
    };
    const remove = button('Remove link', () => {
      dialog.close();
      this.restoreSelection(range);
      this.format('unlink');
    });
    const dialog = openDialog('Link', [
      element('form', { on: { submit: apply } }, [
        labelled('Address', address),
        problem,
        element('div', { className: 'button-row' }, [element('button', { className: 'button primary' }, ['Add link']), remove]),
      ]),
    ]);
    address.focus();
  }

  openImageDialog() {
    const range = this.selection();
    const file = element('input', { className: 'input', type: 'file', accept: 'image/*', required: true });
    const alt = element('input', { className: 'input', type: 'text', maxLength: 300 });
    const add = (event) => {
      event.preventDefault();
      dialog.close();
      this.restoreSelection(range);
      this.insertImage(file.files[0], alt.value);
    };
    const dialog = openDialog('Image', [
      element('form', { on: { submit: add } }, [
        labelled('File', file),
        labelled('Description for people who cannot see it', alt),
        element('div', { className: 'button-row' }, [element('button', { className: 'button primary' }, ['Add image'])]),
      ]),
    ]);
  }
}
