import * as Cesium from 'cesium';
import { tileStyle } from './asset-style.js';
import { apiJson } from '../api.js';
import { VoxelLayer } from './voxel-layer.js';

const API = '/api/v1';
const MOST_FEATURES_SAMPLED = 5000;
const MOST_VALUES_LISTED = 50;
const MARKER_PIXELS = 24;
const VECTOR_STYLE = { color: "color('#f28e2b')", lineWidth: 3, pointSize: 8 };

function keyed(path, tileKey) {
  return `${path}?tile_key=${encodeURIComponent(tileKey)}`;
}

export function assetUrl({ id, asset_type: type, tile_key: tileKey }) {
  if (type === 'terrain') return keyed(`${API}/terrain/bundles/${id}`, tileKey);
  if (type === 'imagery') return keyed(`${API}/assets/${id}/imagery/tilejson.json`, tileKey);
  if (type === 'czml') return keyed(`${API}/assets/${id}/czml`, tileKey);
  return keyed(`${API}/assets/${id}/tileset.json`, tileKey);
}

// a hosted KML is doc.kml or doc.kmz, and only the server knows which
async function documentUrl(asset) {
  if (asset.document_path) return keyed(asset.document_path, asset.tile_key);
  return (await apiJson(`/v1/assets/${asset.id}/endpoint`)).url;
}

class TilesetLayer {
  constructor(widget, tileset, asset) {
    this.widget = widget;
    this.tileset = widget.scene.primitives.add(tileset);
    this.isPointCloud = asset.asset_type === 'pointcloud';
    this.isVector = asset.asset_type === 'vector';
    this.boundingSphere = tileset.boundingSphere;
  }

  show(isShown, style) {
    this.tileset.show = isShown;
    const definition = style ? tileStyle(style, { isPointCloud: this.isPointCloud, isVector: this.isVector }) : undefined;
    const drawn = this.isVector ? { ...VECTOR_STYLE, ...definition } : definition;
    this.tileset.style = drawn && new Cesium.Cesium3DTileStyle(drawn);
    // the default mode multiplies the style colour with the model's, which the legend does not show
    this.tileset.colorBlendMode = definition
      ? Cesium.Cesium3DTileColorBlendMode.REPLACE
      : Cesium.Cesium3DTileColorBlendMode.HIGHLIGHT;
  }

  // only the features of tiles loaded for the current view are read
  properties() {
    const samples = new Map();
    let sampled = 0;
    const readTile = (tile) => {
      const content = tile.content;
      for (let index = 0; index < (content?.featuresLength ?? 0) && sampled < MOST_FEATURES_SAMPLED; index += 1) {
        sampled += 1;
        const feature = content.getFeature(index);
        for (const name of feature.getPropertyIds()) {
          const value = feature.getProperty(name);
          if (value === undefined || value === null || typeof value === 'object') continue;
          if (!samples.has(name)) samples.set(name, new Set());
          if (typeof value === 'number' || samples.get(name).size < MOST_VALUES_LISTED) samples.get(name).add(value);
        }
      }
      tile.children.forEach(readTile);
    };
    if (this.tileset.root) readTile(this.tileset.root);
    return samples;
  }

  remove() {
    this.widget.scene.primitives.remove(this.tileset);
  }
}

class ImageryLayer {
  constructor(widget, layer, rectangle) {
    this.widget = widget;
    this.layer = layer;
    this.boundingSphere = Cesium.BoundingSphere.fromRectangle3D(rectangle);
  }

  show(isShown, style) {
    this.layer.show = isShown;
    this.layer.alpha = style?.type === 'solid' ? style.opacity : 1;
  }

  remove() {
    this.widget.imageryLayers.remove(this.layer);
  }
}

class DataSourceLayer {
  constructor(widget, source) {
    this.widget = widget;
    this.source = source;
    // a KML without times has no clock, and a GeoJSON source has no such property
    this.clock = source.clock;
    widget.dataSources.add(source);
  }

  show(isShown) {
    this.source.show = isShown;
  }

  remove() {
    this.widget.dataSources.remove(this.source, true);
  }
}

class TerrainLayer {
  constructor(provider, rectangle) {
    this.terrainProvider = provider;
    this.boundingSphere = Cesium.BoundingSphere.fromRectangle3D(rectangle);
  }

  show() {}

  remove() {}
}

async function loadImagery(widget, asset) {
  const response = await fetch(assetUrl(asset));
  if (!response.ok) throw new Error(`the server answered ${response.status}`);
  const tileJson = await response.json();
  const rectangle = Cesium.Rectangle.fromDegrees(...tileJson.bounds);
  const provider = new Cesium.UrlTemplateImageryProvider({
    url: tileJson.tiles[0],
    maximumLevel: tileJson.maxzoom,
    minimumLevel: tileJson.minzoom,
    rectangle,
  });
  return new ImageryLayer(widget, widget.imageryLayers.addImageryProvider(provider), rectangle);
}

export function deepestTileBounds(available) {
  const level = available.findLastIndex((ranges) => ranges.length > 0);
  const ranges = available[level];
  // quantized-mesh levels start at two tiles of 180 degrees
  const tileDegrees = 180 / 2 ** level;
  return [
    Math.min(...ranges.map((range) => range.startX)) * tileDegrees - 180,
    Math.min(...ranges.map((range) => range.startY)) * tileDegrees - 90,
    (Math.max(...ranges.map((range) => range.endX)) + 1) * tileDegrees - 180,
    (Math.max(...ranges.map((range) => range.endY)) + 1) * tileDegrees - 90,
  ];
}

async function loadTerrain(asset) {
  const response = await fetch(`${API}/terrain/bundles/${asset.id}/layer.json?tile_key=${encodeURIComponent(asset.tile_key)}`);
  if (!response.ok) throw new Error(`the server answered ${response.status}`);
  const { available } = await response.json();
  const provider = await Cesium.CesiumTerrainProvider.fromUrl(assetUrl(asset));
  return new TerrainLayer(provider, Cesium.Rectangle.fromDegrees(...deepestTileBounds(available)));
}

export async function loadAssetLayer(widget, asset) {
  switch (asset.asset_type) {
    case 'imagery':
      return loadImagery(widget, asset);
    case 'terrain':
      return loadTerrain(asset);
    case 'czml':
      return new DataSourceLayer(widget, await Cesium.CzmlDataSource.load(assetUrl(asset)));
    case 'kml':
      return new DataSourceLayer(widget, await Cesium.KmlDataSource.load(await documentUrl(asset), {
        camera: widget.camera, canvas: widget.canvas, clampToGround: true,
      }));
    case 'geojson':
      return new DataSourceLayer(widget, await Cesium.GeoJsonDataSource.load(await documentUrl(asset), {
        clampToGround: true, markerSize: MARKER_PIXELS,
      }));
    case 'vector':
      return new TilesetLayer(
        widget,
        await Cesium.Cesium3DTileset.fromUrl(assetUrl(asset), {
          showCreditsOnScreen: true, scene: widget.scene, heightReference: Cesium.HeightReference.CLAMP_TO_TERRAIN,
        }),
        asset,
      );
    case 'voxels':
      return new VoxelLayer(widget, await Cesium.Cesium3DTilesVoxelProvider.fromUrl(assetUrl(asset))).ready();
    default:
      return new TilesetLayer(
        widget,
        await Cesium.Cesium3DTileset.fromUrl(assetUrl(asset), { showCreditsOnScreen: true }),
        asset,
      );
  }
}
