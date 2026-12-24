import * as Cesium from 'cesium';
import { PALETTES } from './asset-style.js';

// tiletopia writes NC_FILL_FLOAT, 9.969e36, where a voxel has no value
const LEAST_MISSING_VALUE = 9e36;

function shaderFloat(value) {
  return Number.isInteger(value) ? value.toFixed(1) : String(value);
}

function shaderColor(color) {
  const { red, green, blue } = Cesium.Color.fromCssColorString(color);
  return `vec3(${[red, green, blue].map(shaderFloat).join(', ')})`;
}

export function voxelShaderText({ property, minimum, maximum, colors }) {
  const mixes = colors.slice(1).map(
    (color, index) => `  color = mix(color, ${shaderColor(color)}, clamp(place - ${shaderFloat(index)}, 0.0, 1.0));`,
  );
  return `void fragmentMain(FragmentInput fsInput, inout czm_modelMaterial material) {
  float value = fsInput.metadata.${property};
  float place = clamp((value - ${shaderFloat(minimum)}) / ${shaderFloat(maximum - minimum)}, 0.0, 1.0) * ${shaderFloat(colors.length - 1)};
  vec3 color = ${shaderColor(colors[0])};
${mixes.join('\n')}
  material.diffuse = color;
  material.alpha = value > ${shaderFloat(LEAST_MISSING_VALUE)} ? 0.0 : 1.0;
}`;
}

export function voxelStyle({ names, minimumValues, maximumValues }, style) {
  // the property goes into shader code, so only a name of the tileset may
  const isUsable = style?.type === 'graduated' && names.includes(style.property);
  if (isUsable) return style;
  const [property] = names;
  const minimum = minimumValues[0][0];
  const maximum = maximumValues[0][0];
  return {
    type: 'graduated', property, legend_title: property, minimum, maximum: maximum > minimum ? maximum : minimum + 1,
    colors: PALETTES['Blue to yellow'], stepped: false,
  };
}

export class VoxelLayer {
  constructor(widget, provider) {
    this.widget = widget;
    this.provider = provider;
    this.primitive = widget.scene.primitives.add(new Cesium.VoxelPrimitive({ provider }));
    this.primitive.nearestSampling = true;
  }

  get boundingSphere() {
    return this.primitive.boundingSphere;
  }

  ready() {
    const { scene } = this.widget;
    return new Promise((resolve) => {
      const stop = scene.postRender.addEventListener(() => {
        if (!this.primitive.ready) return;
        stop();
        resolve(this);
      });
    });
  }

  show(isShown, style) {
    this.primitive.show = isShown;
    if (!isShown) return;
    this.primitive.customShader = new Cesium.CustomShader({ fragmentShaderText: voxelShaderText(voxelStyle(this.provider, style)) });
    const isUnderground = this.provider.shape === Cesium.VoxelShapeType.ELLIPSOID && this.primitive.maxBounds.z <= 0;
    const { translucency } = this.widget.scene.globe;
    translucency.enabled = isUnderground;
    translucency.frontFaceAlpha = 0.35;
  }

  defaultStyle() {
    return voxelStyle(this.provider, null);
  }

  properties() {
    const { names, minimumValues, maximumValues } = this.provider;
    return new Map(names.map((name, index) => [name, new Set([minimumValues[index][0], maximumValues[index][0]])]));
  }

  remove() {
    this.widget.scene.primitives.remove(this.primitive);
  }
}

export function voxelRows(cell) {
  return cell.getNames().map((name) => {
    const value = cell.getProperty(name);
    return [name, value > LEAST_MISSING_VALUE ? 'No value' : String(value)];
  });
}
