import { apiFetch } from './api.js';
import { element, labelled, select } from './dom.js';

const TILE = '';
const EXTENSIONS = {
  hosted: { kml: 'kml', kmz: 'kml', geojson: 'geojson', json: 'geojson', topojson: 'geojson' },
  raster: ['tif', 'tiff', 'asc', 'flt', 'img', 'zip'],
  placed: ['gltf', 'glb', 'obj', 'fbx', 'dae', 'dxf', 'gml', 'ifc', 'xml', 'landxml', 'ply', 'spz', 'zip'],
  accepted: [
    'las', 'laz', 'e57', 'ply', 'spz', 'tif', 'tiff', 'hgt', 'dt0', 'dt1', 'dt2', 'asc', 'flt', 'img', 'jpg', 'jpeg', 'png', 'jp2', 'j2k',
    'gltf', 'glb', 'obj', 'fbx', 'dae', 'dxf', 'ifc', 'ifczip', 'xml', 'landxml', 'gml', 'geojson', 'json', 'topojson', 'gpkg', 'kml', 'kmz', 'czml', 'nc', 'nc4',
    'zip',
  ],
};

function extensionOf(file) {
  return file.name.split('.').at(-1).toLowerCase();
}

export function assetTypeChoices(extension) {
  const hosted = EXTENSIONS.hosted[extension];
  if (hosted) return [[TILE, 'Tile it'], [hosted, 'Keep the file as it is']];
  if (EXTENSIONS.raster.includes(extension)) return [[TILE, 'Decide by the file'], ['imagery', 'Imagery'], ['terrain', 'Terrain']];
  return [];
}

function placementFields(extension) {
  const field = (name, properties) => element('input', { className: 'input', name, ...properties });
  const crs = labelled('Coordinate system, if the file names none', field('crs', { placeholder: 'EPSG:32632' }));
  if (!EXTENSIONS.placed.includes(extension)) return [crs];
  return [
    element('div', { className: 'field-pair' }, [
      labelled('Longitude', field('longitude', { type: 'number', step: 'any', min: '-180', max: '180' })),
      labelled('Latitude', field('latitude', { type: 'number', step: 'any', min: '-90', max: '90' })),
    ]),
    crs,
  ];
}

export function uploadBody(file, options) {
  const body = new FormData();
  for (const [name, value] of options) if (value !== '') body.append(name, value);
  body.append('file', file);
  return body;
}

export function wireUploadForm(section, { onUploaded }) {
  const input = section.querySelector('#file-input');
  const options = section.querySelector('#upload-options');
  const send = section.querySelector('#upload-btn');
  const status = section.querySelector('#upload-status');
  input.accept = EXTENSIONS.accepted.map((extension) => `.${extension}`).join();

  const report = (text, isProblem = false) => {
    status.textContent = text;
    status.className = isProblem ? 'problem' : 'hint';
  };

  input.addEventListener('change', () => {
    report('');
    const [file] = input.files;
    if (!file) {
      options.replaceChildren();
      return;
    }
    const extension = extensionOf(file);
    const choices = assetTypeChoices(extension);
    options.replaceChildren(
      ...(choices.length ? [labelled('Make', select(choices, TILE, () => {}, { name: 'asset_type' }))] : []),
      ...placementFields(extension),
    );
  });

  send.addEventListener('click', async () => {
    const [file] = input.files;
    if (!file) {
      report('Choose a file first.', true);
      return;
    }
    send.disabled = true;
    report('Uploading');
    try {
      const fields = [...options.querySelectorAll('[name]')].map(({ name, value }) => [name, value.trim()]);
      const response = await apiFetch('/api/v1/assets', { method: 'POST', body: uploadBody(file, fields) });
      if (!response.ok) throw new Error((await response.text()) || `the server answered ${response.status}`);
      const asset = await response.json();
      input.value = '';
      options.replaceChildren();
      report('Uploaded');
      window.location.hash = `#/assets/${asset.id}`;
      await onUploaded();
    } catch (error) {
      report(error.message, true);
    } finally {
      send.disabled = false;
    }
  });
}
