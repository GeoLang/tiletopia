const COLOR_WITHOUT_VALUE = '#8b949e';

export const PALETTES = {
  'Blue to yellow': ['#2c3e8f', '#2a8f8c', '#7fc866', '#f7e34a'],
  'Blue to red': ['#2166ac', '#92c5de', '#f7f7f7', '#f4a582', '#b2182b'],
  'Light to dark blue': ['#deebf7', '#9ecae1', '#4292c6', '#08519c'],
  'Yellow to red': ['#ffffb2', '#fecc5c', '#fd8d3c', '#e31a1c'],
};

export const CATEGORY_COLORS = [
  '#4e79a7', '#f28e2b', '#59a14f', '#e15759', '#76b7b2', '#edc948', '#b07aa1', '#9c755f',
  '#ff9da7', '#bab0ac', '#d37295', '#b6992d',
];

function srgbToLinear(channel) {
  const value = channel / 255;
  return value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4;
}

function linearColor(color) {
  const channels = [1, 3, 5].map((start) => Math.round(srgbToLinear(Number.parseInt(color.slice(start, start + 2), 16)) * 255));
  return `#${channels.map((channel) => channel.toString(16).padStart(2, '0')).join('')}`;
}

function quoted(text) {
  if (!text.includes("'")) return `'${text}'`;
  if (!text.includes('"')) return `"${text}"`;
  return null;
}

export function canBeStyled(property) {
  return property !== '' && !property.includes('}') && !property.includes('\\') && quoted(property) !== null;
}

function categoryTest(property, value, isPointCloud) {
  // point clouds are styled in a shader, which has numbers and no strings
  if (isPointCloud) return Number.isFinite(Number(value)) && value.trim() !== '' ? `${property} === ${Number(value)}` : null;
  const text = quoted(value);
  return text && `String(${property}) === ${text}`;
}

function bandLimits({ minimum, maximum, colors }) {
  const width = (maximum - minimum) / colors.length;
  return colors.map((color, index) => ({ color, from: minimum + index * width, to: minimum + (index + 1) * width }));
}

function graduatedConditions(property, style, absentColor) {
  const { minimum, maximum, colors } = style;
  const above = ['true', `color('${colors.at(-1)}')`];
  const absent = [`${property} === undefined || ${property} === null`, `color('${absentColor}')`];
  if (style.stepped) {
    const bands = bandLimits(style).slice(0, -1);
    return [absent, ...bands.map(({ color, to }) => [`${property} < ${to}`, `color('${color}')`]), above];
  }
  const width = (maximum - minimum) / (colors.length - 1);
  const blends = colors.slice(1).map((color, index) => {
    const from = minimum + index * width;
    return [
      `${property} < ${from + width}`,
      `mix(color('${colors[index]}'), color('${color}'), (${property} - ${from}) / ${width})`,
    ];
  });
  return [absent, [`${property} <= ${minimum}`, `color('${colors[0]}')`], ...blends, above];
}

export function tileStyle(style, { isPointCloud, isVector = false }) {
  // CesiumJS reads the style colour of a model as linear and draws it lighter, that of points and vector tiles as it is
  const styleColor = isPointCloud || isVector ? (color) => color : linearColor;
  if (style.type === 'solid') return { color: `color('${styleColor(style.color)}', ${style.opacity})` };
  if (!canBeStyled(style.property)) return undefined;
  const property = `\${feature[${quoted(style.property)}]}`;
  if (style.type === 'graduated') {
    // undefined and null have no counterpart in the point cloud shader
    const colors = style.colors.map(styleColor);
    const conditions = graduatedConditions(property, { ...style, colors }, styleColor(COLOR_WITHOUT_VALUE)).slice(isPointCloud ? 1 : 0);
    return { color: { conditions } };
  }
  const conditions = style.categories
    .map(({ value, color }) => [categoryTest(property, value, isPointCloud), `color('${styleColor(color)}')`])
    .filter(([test]) => test !== null);
  const other = styleColor(COLOR_WITHOUT_VALUE);
  return { color: { conditions: [...conditions, ['true', `color('${other}')`]] } };
}

function shortNumber(value) {
  return Number(value.toPrecision(5)).toString();
}

export function legend(style) {
  if (!style || style.type === 'solid') return undefined;
  const title = style.legend_title || style.property;
  if (style.type === 'categorized') {
    return { title, rows: style.categories.map(({ label, value, color }) => ({ color, label: label || value })) };
  }
  if (style.stepped) {
    return {
      title,
      rows: bandLimits(style).map(({ color, from, to }) => ({ color, label: `${shortNumber(from)} to ${shortNumber(to)}` })),
    };
  }
  return {
    title,
    gradient: { colors: style.colors, from: shortNumber(style.minimum), to: shortNumber(style.maximum) },
  };
}
