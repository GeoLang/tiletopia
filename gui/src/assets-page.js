import { apiJson, signedInClaims } from './api.js';
import { cesiumSnippet } from './cesium-snippet.js';
import { button, element, formatBytes, formatDate, labelled, table } from './dom.js';
import { isUnfinished, jobsTable, statusBadge } from './jobs-table.js';
import { renderLegends } from './story/legend-view.js';
import { StoryScene } from './story/story-scene.js';

const SEARCH_DELAY_MILLISECONDS = 250;
const JOB_REFRESH_MILLISECONDS = 2000;
const ASSETS_URL = '/api/v1/assets';

function assetTable(assets) {
  if (!assets.length) return element('p', { className: 'hint' }, ['No assets match.']);
  return table('Assets', ['Name', 'Type', 'Status', 'Size', 'Added'], assets.map((asset) => [
    element('a', { href: `#/assets/${asset.id}` }, [asset.name]),
    asset.asset_type,
    statusBadge(asset.status),
    formatBytes(asset.size_bytes),
    formatDate(asset.created_at),
  ]));
}

async function showList(root) {
  if (!signedInClaims()) {
    root.replaceChildren(element('div', { className: 'feature-panel' }, [element('h2', {}, ['Assets']), element('p', {}, ['Log in to see your assets.'])]));
    return undefined;
  }
  const results = element('div', { 'aria-live': 'polite' });
  let searches = 0;
  let timer = null;
  const find = async () => {
    searches += 1;
    const current = searches;
    const text = search.value.trim();
    const assets = await apiJson(text ? `${ASSETS_URL}?q=${encodeURIComponent(text)}` : ASSETS_URL);
    if (current === searches) results.replaceChildren(assetTable(assets));
  };
  const search = element('input', {
    className: 'input',
    type: 'search',
    on: {
      input: () => {
        clearTimeout(timer);
        timer = setTimeout(find, SEARCH_DELAY_MILLISECONDS);
      },
    },
  });
  await find();
  root.replaceChildren(element('div', { className: 'feature-panel wide' }, [
    element('h2', {}, ['Assets']),
    labelled('Search names and descriptions', search),
    results,
  ]));
  return () => clearTimeout(timer);
}

function detailsForm(asset, ionAsset, mayWrite, onSaved) {
  const name = element('input', { className: 'input', value: asset.name, maxLength: 255, required: true, readOnly: !mayWrite });
  const description = element('textarea', { className: 'input', value: asset.description, rows: 4, readOnly: !mayWrite });
  const attribution = element('input', { className: 'input', value: ionAsset.attribution, maxLength: 2000, readOnly: !mayWrite });
  const status = element('span', { role: 'status', className: 'save-status' });
  const save = async (event) => {
    event.preventDefault();
    try {
      await apiJson(`/v1/assets/${asset.id}`, {
        method: 'PATCH', body: { name: name.value, description: description.value, attribution: attribution.value },
      });
      status.textContent = 'Saved';
      onSaved(name.value);
    } catch (error) {
      status.textContent = `Not saved: ${error.message}`;
    }
  };
  return element('form', { on: { submit: save } }, [
    labelled('Name', name),
    labelled('Description', description),
    labelled('Attribution shown on maps, links as [name](https://address)', attribution),
    ...(mayWrite ? [element('div', { className: 'button-row' }, [element('button', { className: 'button primary' }, ['Save']), status])] : []),
  ]);
}

function accessSection(asset) {
  const status = element('p', { className: 'problem', role: 'alert' });
  const isPublic = element('input', {
    type: 'checkbox',
    checked: asset.public,
    on: {
      change: async () => {
        try {
          await apiJson(`${ASSETS_URL}/${asset.id}`, { method: 'PATCH', body: { public: isPublic.checked } });
          status.textContent = '';
        } catch (error) {
          isPublic.checked = !isPublic.checked;
          status.textContent = error.message;
        }
      },
    },
  });
  const remove = button('Delete asset', async () => {
    if (!window.confirm(`Delete the asset "${asset.name}"?`)) return;
    try {
      await apiJson(`${ASSETS_URL}/${asset.id}`, { method: 'DELETE' });
      window.location.hash = '#/assets';
    } catch (error) {
      status.textContent = error.message;
    }
  });
  return element('section', {}, [
    element('h3', { className: 'section-title' }, ['Access']),
    element('label', { className: 'check' }, [isPublic, 'Anyone who has the tile address can load the tiles']),
    remove,
    status,
  ]);
}

function snippetSection(asset, ionAsset) {
  const text = cesiumSnippet({
    assetType: asset.asset_type, ionId: ionAsset.id, server: window.location.origin, token: 'your access token',
  });
  const copy = button('Copy', async () => {
    await navigator.clipboard.writeText(text);
    copy.textContent = 'Copied';
  });
  return element('section', {}, [
    element('h3', { className: 'section-title' }, ['Load it in CesiumJS']),
    element('pre', { className: 'snippet', tabIndex: 0 }, [element('code', {}, [text])]),
    copy,
    element('p', { className: 'hint' }, ['Make a token that may load assets on the page ', element('a', { href: '#/tokens' }, ['Access tokens']), '.']),
  ]);
}

async function showPreview({ container, legends, problem, asset }) {
  const endpoint = await apiJson(`/v1/assets/${asset.id}/endpoint`);
  const credited = { ...asset, attribution_html: endpoint.attributions.map(({ html }) => html).join(' ') };
  const scene = new StoryScene(container, { onProblem: (text) => { problem.textContent = text; } });
  const slide = {
    assets: [{ id: asset.id, style: null }], terrain: 'flat', buildings: false, time: null, camera: { longitude: 0 },
  };
  scene.showLayers(slide, new Map([[asset.id, credited]]));
  scene.zoomTo(credited);
  scene.layer(credited).then((layer) => {
    if (layer?.defaultStyle) renderLegends(legends, { assets: [{ style: layer.defaultStyle() }] });
  });
  return scene;
}

function watchedJobs(asset, firstJobs, onFinished) {
  const container = element('section');
  let timer = null;
  const show = (jobs) => {
    container.replaceChildren(...(jobs.length ? [
      element('h3', { className: 'section-title' }, ['Jobs']),
      jobsTable(jobs, new Map([[asset.id, asset.name]]), refresh),
    ] : []));
    if (jobs.some(isUnfinished)) timer = setTimeout(refresh, JOB_REFRESH_MILLISECONDS);
  };
  const refresh = async () => {
    clearTimeout(timer);
    const jobs = await apiJson(`${ASSETS_URL}/${asset.id}/jobs`);
    if (!container.isConnected) return;
    if (jobs.some(isUnfinished)) show(jobs);
    else onFinished();
  };
  show(firstJobs);
  return { container, stop: () => clearTimeout(timer) };
}

async function showAsset(root, assetId) {
  const [asset, ionAsset, jobs] = await Promise.all([
    apiJson(`${ASSETS_URL}/${assetId}`),
    apiJson(`/v1/assets/${assetId}`),
    apiJson(`${ASSETS_URL}/${assetId}/jobs`),
  ]);
  const mayWrite = signedInClaims().role !== 'viewer';
  const isReady = asset.status === 'ready';
  const heading = element('h2', {}, [asset.name]);
  const globe = element('div', { className: 'preview-globe' });
  const legends = element('div', { className: 'legends', hidden: true });
  const problem = element('p', { className: 'problem', role: 'alert' });
  let scene = null;
  let leaveNext = null;
  const watched = watchedJobs(asset, jobs, async () => {
    scene?.destroy();
    scene = null;
    leaveNext = await showAsset(root, assetId);
  });
  root.replaceChildren(element('div', { className: 'feature-panel wide' }, [
    element('a', { href: '#/assets' }, ['All assets']),
    heading,
    element('p', { className: 'meta' }, [
      `${asset.asset_type}, ${asset.status}, ${formatBytes(asset.size_bytes)}, added ${formatDate(asset.created_at)}, id ${ionAsset.id}`,
    ]),
    ...(isReady ? [element('div', { className: 'asset-preview' }, [globe, legends])] : []),
    problem,
    ...(isReady ? [] : [watched.container]),
    detailsForm(asset, ionAsset, mayWrite, (name) => { heading.textContent = name; }),
    ...(isReady ? [snippetSection(asset, ionAsset), watched.container] : []),
    ...(mayWrite ? [accessSection(asset)] : []),
  ]));
  if (isReady) scene = await showPreview({ container: globe, legends, problem, asset });
  return () => {
    watched.stop();
    scene?.destroy();
    leaveNext?.();
  };
}

export function showAssets(root, assetId) {
  return assetId ? showAsset(root, assetId) : showList(root);
}
