import { describe, it, expect, vi } from 'vitest';
import { voxelStyle } from '../../src/story/voxel-layer.js';

vi.mock('cesium', () => ({}));

describe('voxel styles', () => {
  const tileset = { names: ['t_an', 'salt'], minimumValues: [[-2], [0]], maximumValues: [[30], [40]] };

  it('uses the first variable and its range when a slide has no style', () => {
    expect(voxelStyle(tileset, null)).toMatchObject({ property: 't_an', minimum: -2, maximum: 30 });
  });

  it('never puts a name into the shader that the tileset does not have', () => {
    const style = { type: 'graduated', property: 'x; discard', minimum: 0, maximum: 1, colors: ['#000000', '#ffffff'] };
    expect(voxelStyle(tileset, style).property).toBe('t_an');
    expect(voxelStyle(tileset, { ...style, property: 'salt' }).property).toBe('salt');
  });
});
