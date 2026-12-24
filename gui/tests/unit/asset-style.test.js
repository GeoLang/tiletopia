import { describe, it, expect } from 'vitest';
import { legend, tileStyle } from '../../src/story/asset-style.js';

const forFeatures = { isPointCloud: false };
const forPoints = { isPointCloud: true };

describe('asset styles', () => {
  const graduated = {
    type: 'graduated', property: "Year 'built'", legend_title: '', minimum: 1900, maximum: 2000,
    colors: ['#000000', '#808080', '#ffffff'], stepped: false,
  };

  it('blends between the palette colours over the range', () => {
    const { conditions } = tileStyle(graduated, forFeatures).color;
    const property = '${feature["Year \'built\'"]}';
    expect(conditions).toEqual([
      [`${property} === undefined || ${property} === null`, "color('#424c57')"],
      [`${property} <= 1900`, "color('#000000')"],
      [`${property} < 1950`, `mix(color('#000000'), color('#373737'), (${property} - 1900) / 50)`],
      [`${property} < 2000`, `mix(color('#373737'), color('#ffffff'), (${property} - 1950) / 50)`],
      ['true', "color('#ffffff')"],
    ]);
  });

  it('darkens the colour of a model and leaves the colour of points and vector tiles', () => {
    const solid = { type: 'solid', color: '#9c755f', opacity: 0.5 };
    expect(tileStyle(solid, forFeatures).color).toBe("color('#552d1d', 0.5)");
    expect(tileStyle(solid, forPoints).color).toBe("color('#9c755f', 0.5)");
    expect(tileStyle(solid, { isPointCloud: false, isVector: true }).color).toBe("color('#9c755f', 0.5)");
  });

  it('gives each colour an equal step', () => {
    const stepped = { ...graduated, property: 'Year', maximum: 1960, stepped: true };
    expect(tileStyle(stepped, forPoints).color.conditions).toEqual([
      ["${feature['Year']} < 1920", "color('#000000')"],
      ["${feature['Year']} < 1940", "color('#808080')"],
      ['true', "color('#ffffff')"],
    ]);
    expect(legend(stepped).rows.map(({ label }) => label)).toEqual(['1900 to 1920', '1920 to 1940', '1940 to 1960']);
  });

  it('compares categories as text on features and as numbers on points', () => {
    const style = {
      type: 'categorized', property: 'Class', legend_title: 'Class',
      categories: [{ value: '2', label: 'Ground', color: '#8b4513' }, { value: 'wall', label: '', color: '#ff0000' }],
    };
    const tests = (kind) => tileStyle(style, kind).color.conditions.map(([test]) => test);
    expect(tests(forFeatures)).toEqual(["String(${feature['Class']}) === '2'", "String(${feature['Class']}) === 'wall'", 'true']);
    expect(tests(forPoints)).toEqual(["${feature['Class']} === 2", 'true']);
    expect(legend(style).rows.map(({ label }) => label)).toEqual(['Ground', 'wall']);
  });
});
