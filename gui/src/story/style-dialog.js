import { button, element, labelled, openDialog, select } from '../dom.js';
import { CATEGORY_COLORS, PALETTES, canBeStyled } from './asset-style.js';

const MOST_CATEGORIES = 50;
const TYPES = [
  ['none', 'Original colours'],
  ['solid', 'One colour'],
  ['graduated', 'Number range'],
  ['categorized', 'Categories'],
];

function numericRange(values) {
  const numbers = [...(values ?? [])].filter((value) => typeof value === 'number');
  if (!numbers.length) return { minimum: 0, maximum: 1 };
  const minimum = numbers.reduce((least, value) => Math.min(least, value));
  const maximum = numbers.reduce((most, value) => Math.max(most, value));
  return { minimum, maximum: maximum > minimum ? maximum : minimum + 1 };
}

function categoriesOf(values) {
  return [...(values ?? [])].map(String).sort().slice(0, CATEGORY_COLORS.length).map((value, index) => ({
    value, label: value, color: CATEGORY_COLORS[index],
  }));
}

function hasFewValues(values) {
  return values.size > 1 && values.size <= 2 * CATEGORY_COLORS.length;
}

function firstStyle(type, properties) {
  const names = [...properties.keys()].filter(canBeStyled);
  switch (type) {
    case 'solid':
      return { type, color: '#58a6ff', opacity: 1 };
    case 'graduated': {
      const property = names.find((name) => [...properties.get(name)].some((value) => typeof value === 'number')) ?? names[0] ?? '';
      return {
        type, property, legend_title: property, ...numericRange(properties.get(property)),
        colors: PALETTES['Blue to yellow'], stepped: false,
      };
    }
    case 'categorized': {
      const property = names.find((name) => hasFewValues(properties.get(name))) ?? names[0] ?? '';
      return { type, property, legend_title: property, categories: categoriesOf(properties.get(property)) };
    }
    default:
      return null;
  }
}

class StyleForm {
  constructor({ style, properties, typeNames, onChange }) {
    this.style = structuredClone(style);
    this.properties = properties;
    this.onChange = onChange;
    this.types = TYPES.filter(([type]) => typeNames.includes(type));
    this.node = element('div', { className: 'style-form' });
    this.render();
  }

  set(changes, { redraw = false } = {}) {
    this.style = { ...this.style, ...changes };
    if (redraw) this.render();
    if (this.isComplete()) this.onChange(structuredClone(this.style));
  }

  isComplete() {
    if (!this.style || this.style.type === 'solid') return true;
    if (!canBeStyled(this.style.property)) return false;
    return this.style.type !== 'graduated' || this.style.minimum < this.style.maximum;
  }

  render() {
    const type = select(this.types, this.style?.type ?? 'none', (chosen) => {
      this.style = firstStyle(chosen, this.properties);
      this.render();
      if (this.isComplete()) this.onChange(structuredClone(this.style));
    });
    const fields = {
      solid: () => this.solidFields(),
      graduated: () => [...this.propertyFields(), ...this.rangeFields()],
      categorized: () => [...this.propertyFields(), ...this.categoryFields()],
    }[this.style?.type];
    this.node.replaceChildren(labelled('Colour by', type), ...(fields?.() ?? []));
  }

  input(name, type, properties = {}) {
    const read = () => (type === 'number' || type === 'range' ? control.valueAsNumber : control.value);
    const control = element('input', {
      className: 'input',
      type,
      ...properties,
      value: String(this.style[name]),
      on: { input: () => { if (type !== 'number' || Number.isFinite(control.valueAsNumber)) this.set({ [name]: read() }); } },
    });
    return control;
  }

  solidFields() {
    return [
      labelled('Colour', this.input('color', 'color')),
      labelled('Opacity', this.input('opacity', 'range', { min: '0', max: '1', step: '0.05' })),
    ];
  }

  propertyFields() {
    const names = [...this.properties.keys()].filter(canBeStyled);
    const list = element('datalist', { id: 'property-names' }, names.map((name) => element('option', { value: name })));
    const property = element('input', {
      className: 'input',
      value: this.style.property,
      on: {
        change: () => {
          const values = this.properties.get(property.value);
          const derived = this.style.type === 'graduated'
            ? numericRange(values)
            : { categories: categoriesOf(values) };
          this.set({ property: property.value, legend_title: property.value, ...derived }, { redraw: true });
        },
      },
    });
    property.setAttribute('list', 'property-names');
    const hint = names.length ? [] : [element('p', { className: 'hint' }, [
      'No properties are loaded in this view. Zoom to the asset, or write the name of a property.',
    ])];
    return [labelled('Property', property), list, ...hint, labelled('Legend title', this.input('legend_title', 'text'))];
  }

  rangeFields() {
    const palettes = Object.entries(PALETTES);
    const current = palettes.find(([, colors]) => colors.join() === this.style.colors.join())?.[0] ?? palettes[0][0];
    const stepped = element('input', {
      type: 'checkbox', checked: this.style.stepped, on: { change: () => this.set({ stepped: stepped.checked }) },
    });
    return [
      element('div', { className: 'field-pair' }, [
        labelled('From', this.input('minimum', 'number', { step: 'any' })),
        labelled('To', this.input('maximum', 'number', { step: 'any' })),
      ]),
      labelled('Palette', select(palettes.map(([name]) => [name, name]), current, (name) => this.set({ colors: PALETTES[name] }))),
      element('label', { className: 'check' }, [stepped, 'Use separate steps']),
    ];
  }

  categoryFields() {
    const { categories } = this.style;
    const rows = categories.map((category, index) => element('li', { className: 'category' }, [
      this.categoryInput(index, 'color', 'color', 'Colour'),
      this.categoryInput(index, 'value', 'text', 'Value'),
      this.categoryInput(index, 'label', 'text', 'Label'),
      button('Remove', () => this.set({ categories: this.style.categories.toSpliced(index, 1) }, { redraw: true }), {
        className: 'button small', 'aria-label': `Remove ${category.label || category.value}`,
      }),
    ]));
    const add = button('Add category', () => this.set({
      categories: [...this.style.categories, {
        value: '', label: '', color: CATEGORY_COLORS[this.style.categories.length % CATEGORY_COLORS.length],
      }],
    }, { redraw: true }), { className: 'button small', disabled: categories.length >= MOST_CATEGORIES });
    return [element('ul', { className: 'categories' }, rows), add];
  }

  categoryInput(index, name, type, label) {
    const control = element('input', {
      className: 'input',
      type,
      value: this.style.categories[index][name],
      'aria-label': `${label} of category ${index + 1}`,
      on: {
        input: () => {
          const changed = { ...this.style.categories[index], [name]: control.value };
          this.set({ categories: this.style.categories.with(index, changed) });
        },
      },
    });
    return control;
  }
}

export function openStyleDialog({ name, ...form }) {
  const { node } = new StyleForm(form);
  openDialog(`Style of ${name}`, [node]);
}
