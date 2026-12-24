import { element } from '../dom.js';

const LINK_SCHEMES = new Set(['http:', 'https:', 'mailto:']);
const HEADINGS = new Set(['H1', 'H2', 'H3', 'H4', 'H5', 'H6']);
const PARAGRAPH_CONTAINERS = new Set([
  'P', 'DIV', 'SECTION', 'ARTICLE', 'BLOCKQUOTE', 'PRE', 'TABLE', 'THEAD', 'TBODY', 'TR', 'TD', 'TH', 'HEADER',
  'FOOTER', 'MAIN', 'FIGURE', 'FIGCAPTION',
]);
const WITHOUT_TEXT = new Set(['SCRIPT', 'STYLE', 'TEMPLATE', 'TITLE', 'HEAD', 'NOSCRIPT', 'IFRAME', 'OBJECT', 'SVG']);
const UNMARKED = { bold: false, italic: false, link: null };

export function webLink(address) {
  try {
    const url = new URL(address);
    return LINK_SCHEMES.has(url.protocol) ? url.href : null;
  } catch {
    return null;
  }
}

function renderRun({ text, bold, italic, link }) {
  let node = document.createTextNode(text);
  if (italic) node = element('em', {}, [node]);
  if (bold) node = element('strong', {}, [node]);
  const href = link ? webLink(link) : null;
  if (href) node = element('a', { href, target: '_blank', rel: 'noopener noreferrer' }, [node]);
  return node;
}

function renderBlock(block, imageUrl) {
  switch (block.type) {
    case 'heading':
      return element('h3', {}, block.runs.map(renderRun));
    case 'paragraph':
      return element('p', {}, block.runs.map(renderRun));
    case 'list':
      return element(
        block.ordered ? 'ol' : 'ul',
        {},
        block.items.map((runs) => element('li', {}, runs.map(renderRun))),
      );
    case 'image': {
      const image = element('img', { alt: block.alt });
      image.dataset.imageId = block.image_id;
      imageUrl(block.image_id).then(
        (url) => { image.src = url; },
        () => image.classList.add('image-missing'),
      );
      return image;
    }
    default:
      throw new Error(`text block type ${block.type}`);
  }
}

export function renderTextBlocks(blocks, imageUrl) {
  const fragment = document.createDocumentFragment();
  fragment.append(...blocks.map((block) => renderBlock(block, imageUrl)));
  return fragment;
}

function marksOf(node, marks) {
  const weight = node.style?.fontWeight;
  return {
    bold: marks.bold || node.tagName === 'B' || node.tagName === 'STRONG' || weight === 'bold' || Number(weight) >= 600,
    italic: marks.italic || node.tagName === 'I' || node.tagName === 'EM' || node.style?.fontStyle === 'italic',
    link: (node.tagName === 'A' && webLink(node.getAttribute('href'))) || marks.link,
  };
}

function hasSameMarks(first, second) {
  return first.bold === second.bold && first.italic === second.italic && first.link === second.link;
}

function trimmedRuns(runs) {
  const joined = [];
  for (const run of runs) {
    const previous = joined.at(-1);
    if (previous && hasSameMarks(previous, run)) previous.text += run.text;
    else joined.push({ ...run });
  }
  if (joined.length) {
    joined[0].text = joined[0].text.trimStart();
    joined.at(-1).text = joined.at(-1).text.trimEnd();
  }
  return joined.filter((run) => run.text !== '');
}

class BlockReader {
  constructor() {
    this.blocks = [];
    this.runs = [];
    this.blockType = 'paragraph';
  }

  endBlock() {
    const runs = trimmedRuns(this.runs);
    if (runs.length) this.blocks.push({ type: this.blockType, runs });
    this.runs = [];
  }

  readBlock(node, type, marks) {
    this.endBlock();
    const outerType = this.blockType;
    this.blockType = type;
    this.readChildren(node, marks);
    this.endBlock();
    this.blockType = outerType;
  }

  readList(node, marks) {
    this.endBlock();
    const items = [];
    for (const child of node.children) {
      if (child.tagName !== 'LI') continue;
      const reader = new BlockReader();
      reader.readChildren(child, marks);
      reader.endBlock();
      items.push(...reader.blocks.flatMap((block) => block.items ?? (block.runs ? [block.runs] : [])));
    }
    if (items.length) this.blocks.push({ type: 'list', ordered: node.tagName === 'OL', items });
  }

  readChildren(node, marks) {
    for (const child of node.childNodes) this.readNode(child, marks);
  }

  readNode(node, marks) {
    if (node.nodeType === Node.TEXT_NODE) {
      const text = node.data.replace(/\s+/g, ' ');
      if (text) this.runs.push({ text, ...marks });
      return;
    }
    if (node.nodeType !== Node.ELEMENT_NODE || WITHOUT_TEXT.has(node.tagName.toUpperCase())) return;
    if (node.tagName === 'BR') this.endBlock();
    else if (node.tagName === 'UL' || node.tagName === 'OL') this.readList(node, marks);
    else if (node.tagName === 'IMG') this.readImage(node);
    else if (HEADINGS.has(node.tagName)) this.readBlock(node, 'heading', marks);
    else if (PARAGRAPH_CONTAINERS.has(node.tagName)) this.readBlock(node, 'paragraph', marksOf(node, marks));
    else this.readChildren(node, marksOf(node, marks));
  }

  readImage(node) {
    if (!node.dataset.imageId) return;
    this.endBlock();
    this.blocks.push({ type: 'image', image_id: node.dataset.imageId, alt: node.alt });
  }
}

export function readTextBlocks(root) {
  const reader = new BlockReader();
  reader.readChildren(root, UNMARKED);
  reader.endBlock();
  return reader.blocks;
}

export function readPastedHtml(html) {
  // DOMParser documents run no scripts and load no images
  return readTextBlocks(new DOMParser().parseFromString(html, 'text/html').body);
}
