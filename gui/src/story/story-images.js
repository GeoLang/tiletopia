import { apiBlob, postBytes } from '../api.js';

const MOST_SIDE_PIXELS = 1600;
const IMAGE_QUALITY = 0.85;

// drawing on a canvas also leaves out exif data such as the place a photo was taken
async function resizedImage(file) {
  const bitmap = await createImageBitmap(file);
  const scale = Math.min(1, MOST_SIDE_PIXELS / Math.max(bitmap.width, bitmap.height));
  const canvas = document.createElement('canvas');
  canvas.width = Math.max(1, Math.round(bitmap.width * scale));
  canvas.height = Math.max(1, Math.round(bitmap.height * scale));
  canvas.getContext('2d').drawImage(bitmap, 0, 0, canvas.width, canvas.height);
  bitmap.close();
  return new Promise((resolve) => { canvas.toBlob(resolve, 'image/webp', IMAGE_QUALITY); });
}

export class StoryImages {
  constructor(storyUrl) {
    this.imagesUrl = `${storyUrl}/images`;
    this.urls = new Map();
  }

  url(imageId) {
    if (!this.urls.has(imageId)) {
      this.urls.set(imageId, apiBlob(`${this.imagesUrl}/${imageId}`).then((blob) => URL.createObjectURL(blob)));
    }
    return this.urls.get(imageId);
  }

  async upload(file) {
    const { image_id: imageId } = await postBytes(this.imagesUrl, await resizedImage(file));
    return imageId;
  }
}
