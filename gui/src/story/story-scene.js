import * as Cesium from 'cesium';
import { element } from '../dom.js';
import { loadAssetLayer } from './asset-layers.js';
import { cameraPosition, createGlobe, flyToSphere, viewOf } from './globe.js';
import { voxelRows } from './voxel-layer.js';

const FADE_MILLISECONDS = 400;
const PLACE_HEIGHT_METRES = 2000;
const DEGREES_PER_HOUR = 15;
// at an equinox the sun lights both hemispheres
const MORNING_WITHOUT_SLIDE_TIME = Date.UTC(2026, 2, 20, 10);
const TITLE_PROPERTIES = ['title', 'id', 'identifier'];

function morningAt(longitude) {
  const milliseconds = MORNING_WITHOUT_SLIDE_TIME - (longitude / DEGREES_PER_HOUR) * 3_600_000;
  return Cesium.JulianDate.fromDate(new Date(milliseconds));
}

function featureTitle(rows, fallback) {
  const named = rows.find(([name]) => name.toLowerCase().includes('name'))
    ?? TITLE_PROPERTIES.map((title) => rows.find(([name]) => name.toLowerCase() === title)).find(Boolean);
  return named ? String(named[1]) : fallback;
}

export class StoryScene {
  constructor(container, { onProblem }) {
    this.widget = createGlobe(container);
    this.onProblem = onProblem;
    this.layers = new Map();
    this.credits = [];
    this.labels = new Cesium.CustomDataSource('labels');
    this.widget.dataSources.add(this.labels);
    this.fade = element('div', { className: 'scene-fade' });
    container.append(this.fade);
    this.shownSlides = 0;
    this.globalTerrain = null;
    this.buildings = null;
  }

  get camera() {
    return this.widget.camera;
  }

  capturedView() {
    return cameraPosition(this.camera);
  }

  async showSlide(slide, assets, { transition = slide.transition } = {}) {
    this.shownSlides += 1;
    const shown = this.shownSlides;
    this.showLabels(slide.annotations);
    const moved = this.moveTo(slide, transition);
    await Promise.all([this.showLayers(slide, assets, shown), moved]);
  }

  async showLayers(slide, assets, shown = this.shownSlides) {
    const visible = slide.assets
      .map(({ id, style }) => ({ asset: assets.get(id), style }))
      .filter(({ asset }) => asset);
    const loaded = await Promise.all(visible.map(async ({ asset, style }) => ({
      asset, style, layer: await this.layer(asset),
    })));
    const terrainProvider = loaded.find(({ layer }) => layer?.terrainProvider)?.layer.terrainProvider
      ?? await this.baseTerrain(slide.terrain);
    const buildings = slide.buildings ? await this.osmBuildings() : null;
    if (shown !== this.shownSlides || this.widget.isDestroyed()) return;

    const styles = new Map(loaded.map(({ asset, style }) => [asset.id, style]));
    for (const [id, layer] of this.layers) {
      layer.then((settled) => settled?.show(styles.has(id), styles.get(id)));
    }
    if (this.widget.terrainProvider !== terrainProvider) this.widget.terrainProvider = terrainProvider;
    if (this.buildings) this.buildings.then((tileset) => { if (tileset) tileset.show = tileset === buildings; });
    this.showCredits(visible.map(({ asset }) => asset));
    this.setClock(slide, loaded.map(({ layer }) => layer?.clock).find(Boolean));
  }

  layer(asset) {
    if (!this.layers.has(asset.id)) {
      const loading = loadAssetLayer(this.widget, asset).catch((error) => {
        this.onProblem(`${asset.name} did not load: ${error.message}`);
        return null;
      });
      this.layers.set(asset.id, loading);
    }
    return this.layers.get(asset.id);
  }

  async baseTerrain(terrain) {
    if (terrain === 'flat') {
      this.flatTerrain ??= new Cesium.EllipsoidTerrainProvider();
      return this.flatTerrain;
    }
    this.globalTerrain ??= Cesium.CesiumTerrainProvider.fromUrl('/api/v1/terrain/global').catch((error) => {
      this.onProblem(`Global terrain did not load: ${error.message}`);
      return new Cesium.EllipsoidTerrainProvider();
    });
    return this.globalTerrain;
  }

  osmBuildings() {
    this.buildings ??= Cesium.Cesium3DTileset.fromUrl('/api/v1/buildings/osm/tileset.json', {
      showCreditsOnScreen: true,
    }).then(
      (tileset) => this.widget.scene.primitives.add(tileset),
      (error) => {
        this.onProblem(`Buildings did not load: ${error.message}`);
        return null;
      },
    );
    return this.buildings;
  }

  showCredits(assets) {
    const { creditDisplay } = this.widget;
    this.credits.forEach((credit) => creditDisplay.removeStaticCredit(credit));
    this.credits = assets
      .filter((asset) => asset.attribution_html)
      .map((asset) => new Cesium.Credit(asset.attribution_html, true));
    this.credits.forEach((credit) => creditDisplay.addStaticCredit(credit));
  }

  setClock({ time, camera, duration_seconds: duration }, layerClock) {
    const { clock, scene } = this.widget;
    scene.globe.enableLighting = time !== null;
    scene.shadowMap.enabled = time !== null;
    clock.shouldAnimate = false;
    if (time) {
      clock.startTime = Cesium.JulianDate.fromIso8601(time.start);
      clock.currentTime = clock.startTime.clone();
      if (!time.stop) return;
      clock.stopTime = Cesium.JulianDate.fromIso8601(time.stop);
      clock.clockRange = Cesium.ClockRange.CLAMPED;
      clock.clockStep = Cesium.ClockStep.SYSTEM_CLOCK_MULTIPLIER;
      clock.multiplier = Cesium.JulianDate.secondsDifference(clock.stopTime, clock.startTime) / duration;
      clock.shouldAnimate = true;
    } else if (layerClock) {
      layerClock.getValue(clock);
      clock.shouldAnimate = true;
    } else {
      clock.clockRange = Cesium.ClockRange.UNBOUNDED;
      clock.currentTime = morningAt(camera.longitude);
    }
  }

  async moveTo(slide, transition) {
    this.camera.cancelFlight();
    const view = viewOf(slide.camera);
    const wantsLessMotion = window.matchMedia('(prefers-reduced-motion: reduce)').matches;
    if (transition === 'cut' || wantsLessMotion) {
      this.camera.setView(view);
      return;
    }
    if (transition === 'fade') {
      this.fade.classList.add('is-dark');
      await new Promise((resolve) => { setTimeout(resolve, FADE_MILLISECONDS); });
      if (this.widget.isDestroyed()) return;
      this.camera.setView(view);
      this.fade.classList.remove('is-dark');
      return;
    }
    await new Promise((resolve) => {
      this.camera.flyTo({ ...view, duration: slide.transition_seconds, complete: resolve, cancel: resolve });
    });
  }

  showLabels(annotations) {
    this.labels.entities.removeAll();
    for (const { text, longitude, latitude, height } of annotations) {
      this.labels.entities.add({
        name: text,
        position: Cesium.Cartesian3.fromDegrees(longitude, latitude, height),
        point: { pixelSize: 8, color: Cesium.Color.WHITE, outlineColor: Cesium.Color.BLACK, outlineWidth: 2, disableDepthTestDistance: Number.POSITIVE_INFINITY },
        label: {
          text,
          font: '15px sans-serif',
          showBackground: true,
          backgroundColor: Cesium.Color.fromCssColorString('#161b22').withAlpha(0.85),
          verticalOrigin: Cesium.VerticalOrigin.BOTTOM,
          pixelOffset: new Cesium.Cartesian2(0, -12),
          disableDepthTestDistance: Number.POSITIVE_INFINITY,
        },
      });
    }
  }

  async zoomTo(asset) {
    const layer = await this.layer(asset);
    if (layer?.boundingSphere) flyToSphere(this.camera, layer.boundingSphere);
    else if (layer) await this.widget.flyTo(layer.source);
  }

  flyToPlace({ geometry, bbox }) {
    const destination = bbox
      ? Cesium.Rectangle.fromDegrees(...bbox)
      : Cesium.Cartesian3.fromDegrees(...geometry.coordinates, PLACE_HEIGHT_METRES);
    this.camera.flyTo({ destination });
  }

  placeAt(windowPosition) {
    const { scene, camera } = this.widget;
    const picked = scene.pickPositionSupported && scene.pick(windowPosition) ? scene.pickPosition(windowPosition) : undefined;
    const position = picked ?? scene.globe.pick(camera.getPickRay(windowPosition), scene);
    if (!position) return null;
    const { longitude, latitude, height } = Cesium.Cartographic.fromCartesian(position);
    return {
      longitude: Cesium.Math.toDegrees(longitude),
      latitude: Cesium.Math.toDegrees(latitude),
      height: Number(height.toFixed(2)),
    };
  }

  featureAt(windowPosition) {
    const picked = this.widget.scene.pick(windowPosition);
    if (picked instanceof Cesium.Cesium3DTileFeature) {
      const rows = picked.getPropertyIds()
        .map((name) => [name, picked.getProperty(name)])
        .filter(([, value]) => value !== undefined && value !== null)
        .map(([name, value]) => [name, typeof value === 'object' ? JSON.stringify(value) : String(value)]);
      return rows.length ? { title: featureTitle(rows, 'Feature'), rows } : null;
    }
    if (picked instanceof Cesium.VoxelCell) return { title: 'Voxel', rows: voxelRows(picked) };
    if (picked?.id instanceof Cesium.Entity && !this.labels.entities.contains(picked.id)) {
      const values = picked.id.properties?.getValue(this.widget.clock.currentTime) ?? {};
      return { title: picked.id.name ?? 'Feature', rows: Object.entries(values).map(([name, value]) => [name, String(value)]) };
    }
    return null;
  }

  onClick(listener) {
    this.widget.screenSpaceEventHandler.setInputAction(
      ({ position }) => listener(position),
      Cesium.ScreenSpaceEventType.LEFT_CLICK,
    );
  }

  destroy() {
    this.widget.destroy();
  }
}
