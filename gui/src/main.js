import * as Cesium from 'cesium';
import 'cesium/Build/Cesium/Widgets/widgets.css';
import './style.css';
import { setCesiumViewer, initRendererSelector, getRendererInfo } from './renderers.js';
import { MeasurementTool } from './measurement.js';
import { AnnotationTool } from './annotations.js';
import { FeaturePicker, StyleEditor } from './feature-picker.js';
import { CollaborationPanel } from './collaboration.js';
import { applyOpenData, loadOsmBuildings } from './open-data.js';
import { applyClassificationStyle, clearClassificationStyle, createClassLegend, highlightClass } from './classification-viz.js';
import { showAdmin } from './admin-page.js';
import { showAssets } from './assets-page.js';
import { element, formatBytes } from './dom.js';
import { showJobs } from './jobs-page.js';
import { showStories } from './stories-page.js';
import { accountLink, openAccountLink, openWaitingInvitation } from './account/account-links.js';
import { logOut, showAccount } from './account/account-page.js';
import { showOrganization } from './account/organization-page.js';
import { openSignInDialog } from './account/sign-in-dialog.js';
import { showTokens } from './tokens-page.js';
import { wireUploadForm } from './upload-form.js';
import { apiFetch, storedToken, LOGGED_IN_EVENT, LOGGED_OUT_EVENT } from './api.js';

// API base URL (proxied in dev, same-origin in production)
const API = '/api/v1';

// Initialize Cesium viewer
const viewer = new Cesium.Viewer('cesium-container', {
  terrain: undefined,
  baseLayerPicker: false,
  geocoder: true,
  animation: false,
  timeline: false,
  homeButton: true,
  sceneModePicker: true,
  navigationHelpButton: false,
  infoBox: true,
  selectionIndicator: true,
  creditContainer: document.createElement('div'),
  baseLayer: new Cesium.ImageryLayer(
    new Cesium.OpenStreetMapImageryProvider({
      url: 'https://tile.openstreetmap.org/',
    })
  ),
});

// Track loaded tilesets
const loadedTilesets = new Map();

// Apply zero-config open data sources (terrain, geocoder, etc.)
applyOpenData(viewer).catch(e => console.warn('Open data setup:', e));

// Wire up multi-renderer
setCesiumViewer(viewer);
initRendererSelector();

// ─── Viewer Tools ────────────────────────────────────────────────────────────

const measureTool = new MeasurementTool(viewer);
const annotationTool = new AnnotationTool(viewer);
const featurePicker = new FeaturePicker(viewer);
const styleEditor = new StyleEditor(viewer, null);
const collabPanel = new CollaborationPanel(viewer);

// Toolbar button wiring
function deactivateToolbar() {
  document.querySelectorAll('.toolbar-btn').forEach(b => b.classList.remove('active'));
  measureTool.clear();
  annotationTool.disable();
  featurePicker.disable();
  styleEditor.hide();
}

document.getElementById('tb-distance').addEventListener('click', (e) => {
  deactivateToolbar();
  e.currentTarget.classList.add('active');
  measureTool.startDistance();
});

document.getElementById('tb-area').addEventListener('click', (e) => {
  deactivateToolbar();
  e.currentTarget.classList.add('active');
  measureTool.startArea();
});

document.getElementById('tb-height').addEventListener('click', (e) => {
  deactivateToolbar();
  e.currentTarget.classList.add('active');
  measureTool.startHeight();
});

document.getElementById('tb-annotate').addEventListener('click', (e) => {
  deactivateToolbar();
  e.currentTarget.classList.add('active');
  annotationTool.enable();
});

document.getElementById('tb-style').addEventListener('click', () => {
  styleEditor.show();
});

document.getElementById('tb-featureinfo').addEventListener('click', (e) => {
  deactivateToolbar();
  e.currentTarget.classList.add('active');
  featurePicker.enable();
});

document.getElementById('tb-clear').addEventListener('click', () => {
  deactivateToolbar();
  annotationTool.clearAll();
});

// Check server health
async function checkHealth() {
  const dot = document.querySelector('.status-dot');
  const text = document.getElementById('status-text');
  try {
    const res = await apiFetch(`${API}/health`);
    if (res.ok) {
      dot.classList.add('connected');
      const data = await res.json();
      text.textContent = `Connected (v${data.version})`;
    }
  } catch {
    dot.classList.remove('connected');
    text.textContent = 'Disconnected';
  }
}

// Fetch and display assets
let listedAssets = '';
const TILESET_TYPES = new Set(['pointcloud', 'model', 'vector']);

async function loadAssets() {
  const list = document.getElementById('asset-list');
  try {
    const res = storedToken() ? await apiFetch(`${API}/assets`) : null;
    const assets = res?.ok ? await res.json() : [];
    // drawing the same list again takes the keyboard focus out of it
    const listed = JSON.stringify(assets);
    if (listed === listedAssets) return;
    listedAssets = listed;
    list.replaceChildren(...assets.map((asset) => element('button', {
      type: 'button',
      className: 'asset-item',
      on: {
        click: () => {
          if (!TILESET_TYPES.has(asset.asset_type)) {
            window.location.hash = `#/assets/${asset.id}`;
            return;
          }
          window.location.hash = '#/viewer';
          loadTileset(asset);
        },
      },
    }, [
      element('span', { className: 'name' }, [asset.name]),
      element('span', { className: `status ${asset.status}` }, [`${asset.status}, ${formatBytes(asset.size_bytes)}`]),
    ])));
  } catch {
    listedAssets = '';
    list.replaceChildren(element('p', { className: 'hint' }, ['The asset list did not load.']));
  }
}

// Load a 3D Tileset into the viewer
async function loadTileset({ id: assetId, tile_key: tileKey }) {
  if (loadedTilesets.has(assetId)) {
    viewer.flyTo(loadedTilesets.get(assetId));
    return;
  }
  try {
    const tileset = await Cesium.Cesium3DTileset.fromUrl(
      `${API}/assets/${assetId}/tileset.json?tile_key=${tileKey}`
    );
    viewer.scene.primitives.add(tileset);
    loadedTilesets.set(assetId, tileset);
    viewer.flyTo(tileset);

    // Connect style editor and annotations to the loaded tileset
    styleEditor.setTileset(tileset);
    annotationTool.setAsset(assetId);
    annotationTool.fetchAnnotations();

    // Connect collaboration panel for this asset
    collabPanel.connect(assetId);
  } catch (e) {
    console.error('Failed to load tileset:', e);
  }
}

wireUploadForm(document.getElementById('upload-section'), { onUploaded: loadAssets });

function showLoginState() {
  const loggedIn = Boolean(storedToken());
  document.getElementById('login-btn').hidden = loggedIn;
  document.getElementById('logged-in').hidden = !loggedIn;
}

document.getElementById('login-btn').addEventListener('click', () => openSignInDialog());
document.getElementById('logout-btn').addEventListener('click', () => logOut());

function sessionChanged() {
  showLoginState();
  loadAssets();
  // drawing the view again loses what the story editor has not saved
  if (!document.querySelector('.story-editor')) showView();
}

window.addEventListener(LOGGED_IN_EVENT, sessionChanged);
window.addEventListener(LOGGED_IN_EVENT, openWaitingInvitation);
window.addEventListener(LOGGED_OUT_EVENT, sessionChanged);

// ─── Panel Navigation ────────────────────────────────────────────────────────

const views = {
  viewer: { panel: 'cesium-container' },
  catalog: { panel: 'panel-catalog', show: loadCatalog },
  assets: { panel: 'panel-assets', show: showAssets },
  jobs: { panel: 'panel-jobs', show: showJobs },
  admin: { panel: 'panel-admin', show: showAdmin },
  stories: { panel: 'panel-stories', show: showStories },
  terrain: { panel: 'panel-terrain', show: loadTerrain },
  account: { panel: 'panel-account', show: showAccount, needsLogin: true },
  organization: { panel: 'panel-account', show: showOrganization, needsLogin: true },
  tokens: { panel: 'panel-tokens', show: showTokens, needsLogin: true },
};
let leaveView = null;
let shownViews = 0;

async function showView() {
  shownViews += 1;
  const current = shownViews;
  leaveView?.();
  leaveView = null;
  const [, name, id] = window.location.hash.split('/');
  const viewName = name in views ? name : 'viewer';
  const { panel: panelId, show, needsLogin } = views[viewName];
  document.querySelectorAll('.nav-btn').forEach((navButton) => {
    const isCurrent = navButton.dataset.view === viewName;
    navButton.classList.toggle('active', isCurrent);
    navButton.toggleAttribute('aria-current', isCurrent);
  });
  document.querySelectorAll('.panel').forEach((panel) => panel.classList.toggle('active', panel.id === panelId));
  document.getElementById('app').classList.toggle('shows-viewer', viewName === 'viewer');
  setMenuOpen(false);
  viewer.useDefaultRenderLoop = viewName === 'viewer';
  if (!show) return;
  const panel = document.getElementById(panelId);
  if (needsLogin && !storedToken()) {
    panel.replaceChildren(element('p', { className: 'feature-panel' }, ['Log in to see this page.']));
    return;
  }
  panel.replaceChildren(element('p', { className: 'feature-panel hint' }, ['Loading']));
  try {
    const leave = await show(panel, id);
    if (current === shownViews) leaveView = leave;
    else leave?.();
  } catch (error) {
    if (current === shownViews) panel.replaceChildren(element('p', { className: 'feature-panel problem', role: 'alert' }, [error.message]));
  }
}

document.querySelectorAll('.nav-btn').forEach((navButton) => {
  navButton.addEventListener('click', () => {
    const hash = `#/${navButton.dataset.view}`;
    if (window.location.hash === hash) showView();
    else window.location.hash = hash;
  });
});
window.addEventListener('hashchange', showView);

const menuButton = document.getElementById('menu-btn');

function setMenuOpen(isOpen) {
  document.getElementById('sidebar').classList.toggle('is-open', isOpen);
  menuButton.setAttribute('aria-expanded', String(isOpen));
}

menuButton.addEventListener('click', () => setMenuOpen(menuButton.getAttribute('aria-expanded') !== 'true'));

// ─── Data Catalog Panel ──────────────────────────────────────────────────────

async function loadCatalog() {
  const panel = document.getElementById('panel-catalog');
  panel.innerHTML = '<div class="feature-panel"><p style="color:var(--muted)">Loading...</p></div>';
  try {
    const res = await apiFetch(`${API}/catalog`);
    const datasets = await res.json();
    const renderers = getRendererInfo();

    const categories = [...new Set(datasets.map(d => d.category))];
    const grouped = {};
    for (const cat of categories) {
      grouped[cat] = datasets.filter(d => d.category === cat);
    }

    const categoryIcons = {
      Terrain: '⛰️', Buildings: '🏢', Imagery: '🛰️',
      PointCloud: '📍', Vector: '🗺️', Weather: '🌤️'
    };

    panel.innerHTML = `<div class="feature-panel">
      <h2>📦 Open Data Catalog</h2>
      <p class="subtitle">Curated open geospatial datasets — no subscriptions required. ${datasets.length} datasets across ${categories.length} categories.</p>

      <div class="card-grid">
        <div class="metric-card"><div class="label">Total Datasets</div><div class="value">${datasets.length}</div></div>
        <div class="metric-card"><div class="label">Categories</div><div class="value">${categories.length}</div></div>
        <div class="metric-card"><div class="label">Renderers</div><div class="value">${renderers.length}</div></div>
        <div class="metric-card"><div class="label">Free / Open</div><div class="value">${datasets.filter(d => d.enabled).length}</div></div>
      </div>

      <h3 class="section-title">Multi-Renderer Support</h3>
      <div class="renderer-grid">
        ${renderers.map(r => `<div class="renderer-card">
          <h4>${r.name}</h4>
          <p>${r.description}</p>
          <div class="feature-tags">${r.features.map(f => `<span class="tag">${f}</span>`).join('')}</div>
        </div>`).join('')}
      </div>

      ${categories.map(cat => `
        <h3 class="section-title">${categoryIcons[cat] || '📁'} ${cat}</h3>
        <table class="data-table">
          <thead><tr><th>Dataset</th><th>Provider</th><th>Format</th><th>Resolution</th><th>Coverage</th><th>Status</th></tr></thead>
          <tbody>${grouped[cat].map(d => `<tr>
            <td><strong>${d.name}</strong><br><span style="color:var(--muted);font-size:0.75rem">${d.description.slice(0,80)}…</span></td>
            <td>${d.provider}</td>
            <td><span class="badge">${d.format}</span></td>
            <td>${d.resolution || '—'}</td>
            <td>${d.coverage.scope === 'Global' ? '🌍 Global' : d.coverage.scope.Regional || d.coverage.scope.National || 'Local'}</td>
            <td>${d.enabled ? '<span class="badge badge-success">Ready</span>' : '<span class="badge badge-warning">API Key</span>'}</td>
          </tr>`).join('')}</tbody>
        </table>
      `).join('')}
    </div>`;
  } catch(e) {
    panel.innerHTML = `<div class="feature-panel"><p style="color:#f85149">Error: ${e.message}</p></div>`;
  }
}

// ─── Terrain Panel ───────────────────────────────────────────────────────────

async function loadTerrain() {
  const panel = document.getElementById('panel-terrain');
  panel.innerHTML = '<div class="feature-panel"><p style="color:var(--muted)">Loading terrain data...</p></div>';
  try {
    const elevRes = await apiFetch(`${API}/elevation/point?lat=37.7749&lon=-122.4194`);
    // 404 when no DEM is staged for the sample point, and the body is text
    const elev = elevRes.ok ? await elevRes.json() : null;
    const elevation = elev
      ? `${elev.elevation_m.toFixed(0)}<span class="unit"> m</span>`
      : 'none staged';
    const source = elev
      ? `${elev.source}, ${elev.resolution_m.toFixed(0)}<span class="unit"> m</span>`
      : 'N/A';
    panel.innerHTML = `<div class="feature-panel">
      <h2>⛰️ Terrain Viewer</h2>
      <p class="subtitle">Quantized mesh terrain with real-time elevation queries</p>
      <div class="card-grid">
        <div class="metric-card"><div class="label">Sample Elevation</div><div class="value">${elevation}</div></div>
        <div class="metric-card"><div class="label">Source</div><div class="value">${source}</div></div>
      </div>
      <h3 class="section-title">Load Terrain into Viewer</h3>
      <button class="play-story-btn" id="load-terrain-btn">Load Quantized Mesh Terrain</button>
    </div>`;
    document.getElementById('load-terrain-btn')?.addEventListener('click', () => {
      const terrainProvider = new Cesium.CesiumTerrainProvider({
        url: `${API}/terrain`,
      });
      viewer.terrainProvider = terrainProvider;
    });
  } catch(e) {
    panel.innerHTML = `<div class="feature-panel"><p style="color:#f85149">Error: ${e.message}</p></div>`;
  }
}

// ─── Time Slider ─────────────────────────────────────────────────────────────

// ─── OSM Buildings (client-side Overpass — no server needed) ─────────────────

document.getElementById('tb-osm')?.addEventListener('click', async () => {
  const btn = document.getElementById('tb-osm');
  const status = document.getElementById('measure-status');
  const setStatus = (msg) => { if (status) status.textContent = msg; };
  btn.classList.add('active');
  btn.textContent = '⏳';
  setStatus('Loading OSM buildings...');
  try {
    const entities = await loadOsmBuildings(viewer);
    if (entities.length > 0) {
      setStatus(`Loaded ${entities.length} buildings`);
      viewer.flyTo(viewer.entities);
    } else {
      setStatus('No buildings found — zoom in closer');
      alert('No buildings found in current view. Try zooming in closer to a city area.');
    }
    btn.textContent = '🏢';
    btn.classList.remove('active');
  } catch (e) {
    console.error('Failed to load OSM buildings:', e);
    setStatus(`Error: ${e.message}`);
    alert(`Failed to load OSM buildings: ${e.message}`);
    btn.textContent = '🏢';
    btn.classList.remove('active');
  }
});

// ─── Classification Visualization ────────────────────────────────────────────

let classifyActive = false;
let classLegend = null;

document.getElementById('tb-classify')?.addEventListener('click', () => {
  classifyActive = !classifyActive;
  const btn = document.getElementById('tb-classify');

  if (classifyActive) {
    btn.classList.add('active');
    // Apply classification colors to all loaded tilesets
    for (const [, tileset] of loadedTilesets) {
      applyClassificationStyle(tileset);
    }
    // Show legend
    if (!classLegend) {
      classLegend = createClassLegend();
      classLegend.addEventListener('click', (e) => {
        const el = e.target.closest('[data-class]');
        if (el) {
          const code = parseInt(el.dataset.class, 10);
          for (const [, ts] of loadedTilesets) {
            highlightClass(ts, code);
          }
        }
      });
    }
    document.getElementById('cesium-container').appendChild(classLegend);
  } else {
    btn.classList.remove('active');
    for (const [, tileset] of loadedTilesets) {
      clearClassificationStyle(tileset);
    }
    classLegend?.remove();
  }
});

document.getElementById('tb-timeslider')?.addEventListener('click', () => {
  const container = document.getElementById('time-slider-container');
  container.style.display = container.style.display === 'none' ? 'flex' : 'none';
});

document.getElementById('time-slider')?.addEventListener('input', (e) => {
  const pct = parseInt(e.target.value);
  const label = document.getElementById('time-label');
  if (pct === 100) {
    label.textContent = 'Latest';
  } else {
    const d = new Date();
    d.setDate(d.getDate() - Math.floor((100 - pct) * 3.65));
    label.textContent = d.toLocaleDateString();
  }
  // Apply temporal filter to loaded tilesets
  const julianDate = Cesium.JulianDate.fromDate(
    pct === 100 ? new Date() : (() => { const d2 = new Date(); d2.setDate(d2.getDate() - Math.floor((100 - pct) * 3.65)); return d2; })()
  );
  viewer.clock.currentTime = julianDate;
});

// Init
const openedLink = accountLink(window.location.hash);
if (openedLink) window.history.replaceState(null, '', window.location.pathname + window.location.search);
showLoginState();
checkHealth();
loadAssets();
showView();
if (openedLink) openAccountLink(openedLink);
else if (storedToken()) openWaitingInvitation();
setInterval(checkHealth, 10000);
setInterval(loadAssets, 5000);
