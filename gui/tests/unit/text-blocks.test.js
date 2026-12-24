import { describe, it, expect } from 'vitest';
import { readPastedHtml, readTextBlocks, renderTextBlocks } from '../../src/story/text-blocks.js';

const loadsNothing = async () => 'blob:image';

function rendered(blocks) {
  const holder = document.createElement('div');
  holder.append(renderTextBlocks(blocks, loadsNothing));
  return holder;
}

const run = (text, marks = {}) => ({ text, bold: false, italic: false, link: null, ...marks });

describe('story text', () => {
  it('reads back what it rendered', () => {
    const blocks = [
      { type: 'heading', runs: [run('Harbour')] },
      { type: 'paragraph', runs: [run('Built in '), run('1890', { bold: true }), run(' by '), run('them', { bold: true, italic: true, link: 'https://example.com/a' })] },
      { type: 'list', ordered: true, items: [[run('one')], [run('two', { italic: true })]] },
      { type: 'image', image_id: '3f0c8f1e-0000-4000-8000-000000000000', alt: 'A pier' },
    ];
    expect(readTextBlocks(rendered(blocks))).toEqual(blocks);
  });

  it('shows markup in stored text as characters', () => {
    const holder = rendered([{ type: 'paragraph', runs: [run('<img src=x onerror=alert(1)>')] }]);
    expect(holder.querySelector('img')).toBeNull();
    expect(holder.textContent).toBe('<img src=x onerror=alert(1)>');
  });

  it('renders no link that runs script, even from a story that was stored with one', () => {
    for (const link of ['javascript:alert(1)', 'data:text/html,x', '/relative']) {
      expect(rendered([{ type: 'paragraph', runs: [run('x', { link })] }]).querySelector('a')).toBeNull();
    }
  });

  it('keeps the words and marks of pasted html and drops the rest', () => {
    const blocks = readPastedHtml(`
      <style>p { color: red }</style><script>alert(1)</script>
      <h1 onclick="alert(1)">Title</h1>
      <div>First <b>bold</b><br>second <a href="javascript:alert(1)">bad</a> <a href="https://example.com">good</a></div>
      <ul><li>one</li><li><p>two</p></li></ul>
      <img src="https://tracker.example/x.png" onerror="alert(1)">
      <span style="font-weight:700">loose</span>`);
    expect(blocks).toEqual([
      { type: 'heading', runs: [run('Title')] },
      { type: 'paragraph', runs: [run('First '), run('bold', { bold: true })] },
      { type: 'paragraph', runs: [run('second bad '), run('good', { link: 'https://example.com/' })] },
      { type: 'list', ordered: false, items: [[run('one')], [run('two')]] },
      { type: 'paragraph', runs: [run('loose', { bold: true })] },
    ]);
  });
});
