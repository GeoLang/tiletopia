import { element } from '../dom.js';
import { legend } from './asset-style.js';

function legendRow({ color, label }) {
  const swatch = element('span', { className: 'legend-swatch' });
  swatch.style.background = color;
  return element('li', {}, [swatch, label]);
}

function legendGradient({ colors, from, to }) {
  const bar = element('div', { className: 'legend-gradient' });
  bar.style.background = `linear-gradient(to right, ${colors.join(', ')})`;
  return element('div', {}, [bar, element('div', { className: 'legend-ends' }, [element('span', {}, [from]), element('span', {}, [to])])]);
}

export function renderLegends(container, slide) {
  const legends = slide.assets.map((asset) => legend(asset.style)).filter(Boolean);
  container.hidden = legends.length === 0;
  container.replaceChildren(
    ...legends.map(({ title, rows, gradient }) => element('section', {}, [
      element('h3', {}, [title]),
      gradient ? legendGradient(gradient) : element('ul', {}, rows.map(legendRow)),
    ])),
  );
}
