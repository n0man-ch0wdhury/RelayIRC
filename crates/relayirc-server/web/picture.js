// Makes pictures ready to be shared.

/** The longer side, in pixels. */
const MAX_SIDE = 2560;

/**
 * Draws a picture anew, so that nothing is sent but what can be seen: photos
 * often say where they were taken. Also makes it fit into `most` bytes.
 */
export async function prepare(file, most) {
  if (file.type === 'image/gif') {
    // Drawing it would stop it from moving.
    if (file.size > most) throw new Error(`This is too large: an animation can have ${megabytes(most)}`);
    return file;
  }
  let bitmap;
  try {
    bitmap = await createImageBitmap(file, { imageOrientation: 'from-image' });
  } catch {
    throw new Error('This is not an image that your browser can open');
  }
  try {
    let scale = Math.min(1, MAX_SIDE / Math.max(bitmap.width, bitmap.height));
    let type = ['image/png', 'image/webp'].includes(file.type) ? file.type : 'image/jpeg';
    for (let attempt = 0; attempt < 8; attempt += 1) {
      const picture = await draw(bitmap, scale, type);
      if (picture && picture.size <= most) return picture;
      // A photo takes far less space as JPEG, and only then is made smaller.
      if (type === 'image/jpeg') scale *= 0.7;
      type = 'image/jpeg';
    }
  } finally {
    bitmap.close();
  }
  throw new Error(`This is too large: an image can have ${megabytes(most)}`);
}

function draw(bitmap, scale, type) {
  const canvas = document.createElement('canvas');
  canvas.width = Math.max(1, Math.round(bitmap.width * scale));
  canvas.height = Math.max(1, Math.round(bitmap.height * scale));
  const context = canvas.getContext('2d');
  if (type === 'image/jpeg') {
    // Which has no transparency, and would show black instead.
    context.fillStyle = 'white';
    context.fillRect(0, 0, canvas.width, canvas.height);
  }
  context.drawImage(bitmap, 0, 0, canvas.width, canvas.height);
  return new Promise((resolve) => { canvas.toBlob(resolve, type, 0.88); });
}

const megabytes = (bytes) => `${Math.round(bytes / 100_000) / 10} MB`;
