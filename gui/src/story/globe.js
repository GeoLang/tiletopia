import * as Cesium from 'cesium';

const OSM_DEEPEST_LEVEL = 19;
const OSM_CREDIT = '© <a href="https://www.openstreetmap.org/copyright" target="_blank" rel="noopener">OpenStreetMap contributors</a>';
const CESIUM_CREDIT = '<a href="https://cesium.com/platform/cesiumjs/" target="_blank" rel="noopener">CesiumJS</a>';

export function createGlobe(container) {
  Cesium.CreditDisplay.cesiumCredit = new Cesium.Credit(CESIUM_CREDIT, true);
  const widget = new Cesium.CesiumWidget(container, {
    baseLayer: new Cesium.ImageryLayer(
      new Cesium.OpenStreetMapImageryProvider({
        url: 'https://tile.openstreetmap.org/',
        credit: new Cesium.Credit(OSM_CREDIT, true),
        maximumLevel: OSM_DEEPEST_LEVEL,
      }),
    ),
    terrainProvider: new Cesium.EllipsoidTerrainProvider(),
    automaticallyTrackDataSourceClocks: false,
    shouldAnimate: false,
  });
  widget.scene.globe.depthTestAgainstTerrain = true;
  widget.canvas.setAttribute('aria-label', 'Map');
  widget.canvas.tabIndex = 0;
  return widget;
}

export function cameraPosition(camera) {
  const { longitude, latitude, height } = camera.positionCartographic;
  const degrees = (radians) => Number(Cesium.Math.toDegrees(radians).toFixed(8));
  return {
    longitude: degrees(longitude),
    latitude: degrees(latitude),
    height: Number(height.toFixed(3)),
    heading: degrees(camera.heading),
    pitch: degrees(camera.pitch),
    roll: degrees(camera.roll),
  };
}

export function viewOf({ longitude, latitude, height, heading, pitch, roll }) {
  return {
    destination: Cesium.Cartesian3.fromDegrees(longitude, latitude, height),
    orientation: {
      heading: Cesium.Math.toRadians(heading),
      pitch: Cesium.Math.toRadians(pitch),
      roll: Cesium.Math.toRadians(roll),
    },
  };
}

export function flyToSphere(camera, boundingSphere, duration = 1.5) {
  camera.flyToBoundingSphere(boundingSphere, {
    duration,
    offset: new Cesium.HeadingPitchRange(0, Cesium.Math.toRadians(-40), boundingSphere.radius * 2.5),
  });
}
