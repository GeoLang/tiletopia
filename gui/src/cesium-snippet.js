const LOADERS = {
  voxels: (id) => [
    `const provider = await Cesium.Cesium3DTilesVoxelProvider.fromUrl(await Cesium.IonResource.fromAssetId(${id}));`,
    'const [name] = provider.names;',
    '// a voxel without a value has 9.969e36',
    'const customShader = new Cesium.CustomShader({ fragmentShaderText: `void fragmentMain(FragmentInput fsInput, inout czm_modelMaterial material) {',
    '  float low = fsInput.metadataStatistics.${name}.min;',
    '  float high = fsInput.metadataStatistics.${name}.max;',
    '  float value = fsInput.metadata.${name};',
    '  material.diffuse = vec3((value - low) / (high - low));',
    '  material.alpha = value > high ? 0.0 : 1.0;',
    '}` });',
    'const voxels = viewer.scene.primitives.add(new Cesium.VoxelPrimitive({ provider, customShader }));',
    'voxels.nearestSampling = true;',
  ],
  imagery: (id) => [
    `const layer = Cesium.ImageryLayer.fromProviderAsync(Cesium.IonImageryProvider.fromAssetId(${id}));`,
    'viewer.imageryLayers.add(layer);',
    'await viewer.zoomTo(layer);',
  ],
  terrain: (id) => [`viewer.terrainProvider = await Cesium.CesiumTerrainProvider.fromIonAssetId(${id});`],
  kml: (id) => [
    `const source = await Cesium.KmlDataSource.load(await Cesium.IonResource.fromAssetId(${id}), { camera: viewer.camera, canvas: viewer.canvas });`,
    'await viewer.dataSources.add(source);',
    'await viewer.zoomTo(source);',
  ],
  geojson: (id) => [
    `const source = await Cesium.GeoJsonDataSource.load(await Cesium.IonResource.fromAssetId(${id}));`,
    'await viewer.dataSources.add(source);',
    'await viewer.zoomTo(source);',
  ],
  vector: (id) => [
    '// lines, points and flat polygons need CesiumJS 1.142 or later',
    `const tileset = await Cesium.Cesium3DTileset.fromIonAssetId(${id}, { scene: viewer.scene, heightReference: Cesium.HeightReference.CLAMP_TO_TERRAIN });`,
    'viewer.scene.primitives.add(tileset);',
    'await viewer.zoomTo(tileset);',
  ],
  czml: (id) => [
    `const source = await Cesium.CzmlDataSource.load(await Cesium.IonResource.fromAssetId(${id}));`,
    'await viewer.dataSources.add(source);',
    'await viewer.zoomTo(source);',
  ],
};

function tilesetLines(id) {
  return [
    `const tileset = await Cesium.Cesium3DTileset.fromIonAssetId(${id});`,
    'viewer.scene.primitives.add(tileset);',
    'await viewer.zoomTo(tileset);',
  ];
}

export function cesiumSnippet({ assetType, ionId, server, token }) {
  return [
    `Cesium.Ion.defaultServer = '${server}/';`,
    `Cesium.Ion.defaultAccessToken = '${token}';`,
    '',
    "const viewer = new Cesium.Viewer('cesiumContainer', { baseLayer: false, baseLayerPicker: false });",
    ...(LOADERS[assetType] ?? tilesetLines)(ionId),
  ].join('\n');
}
