import { describe, it, expect } from 'vitest';
import { assetTypeChoices, uploadBody } from '../../src/upload-form.js';

describe('upload form', () => {
  it('offers hosting for documents and a layer kind for rasters', () => {
    const values = (extension) => assetTypeChoices(extension).map(([value]) => value);
    expect(values('kmz')).toEqual(['', 'kml']);
    expect(values('topojson')).toEqual(['', 'geojson']);
    expect(values('img')).toEqual(['', 'imagery', 'terrain']);
    expect(values('laz')).toEqual([]);
  });

  it('leaves out the fields that were not filled in', () => {
    const body = uploadBody(new File(['x'], 'a.spz'), [['longitude', '7.4'], ['latitude', '46.9'], ['crs', '']]);
    expect([...body.keys()]).toEqual(['longitude', 'latitude', 'file']);
  });
});
