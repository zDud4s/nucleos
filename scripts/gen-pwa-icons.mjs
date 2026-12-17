/**
 * One-off generator for the PWA icons in `shell/public/icons/`. The PNGs are committed; this runs
 * in no gate and never in a build. Re-run it only when the source logo changes:
 *
 *   node scripts/gen-pwa-icons.mjs
 *
 * No image dependency on purpose: a minimal PNG codec on `node:zlib` is enough for an 8-bit,
 * non-interlaced source, and keeps `package.json` free of a native module for a script run once.
 *
 * Source: `shell/src-tauri/icons/icon.png` (512x512). No new logo is drawn.
 *   icon-192.png               resize
 *   icon-512.png               copy
 *   icon-512-maskable.png      background colour + logo at 80% (inside the maskable safe zone)
 *   apple-touch-icon-180.png   resize onto an opaque background (iOS rounds and fills it itself)
 */
import { readFileSync, writeFileSync, mkdirSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { inflateSync, deflateSync } from "node:zlib";

const REPO = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const SOURCE = join(REPO, "shell/src-tauri/icons/icon.png");
const OUT = join(REPO, "shell/public/icons");

/** The dark background token (`--bg` in shell/src/tokens.css), also the manifest colours. */
const BACKGROUND = [0x0a, 0x0c, 0x0f];

/* ------------------------------------------------------------------ PNG codec */

const SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

function crc32(buf) {
  let c;
  let crc = 0xffffffff;
  for (let n = 0; n < buf.length; n++) {
    c = (crc ^ buf[n]) & 0xff;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    crc = (crc >>> 8) ^ c;
  }
  return (crc ^ 0xffffffff) >>> 0;
}

function chunk(type, data) {
  const head = Buffer.alloc(8);
  head.writeUInt32BE(data.length, 0);
  head.write(type, 4, "latin1");
  const tail = Buffer.alloc(4);
  tail.writeUInt32BE(crc32(Buffer.concat([head.subarray(4), data])), 0);
  return Buffer.concat([head, data, tail]);
}

/** Decode to `{ width, height, data }` with `data` as straight RGBA, 8 bits per channel. */
function decode(file) {
  if (!file.subarray(0, 8).equals(SIGNATURE)) throw new Error("not a PNG");
  let pos = 8;
  let header = null;
  let palette = null;
  const parts = [];
  while (pos < file.length) {
    const length = file.readUInt32BE(pos);
    const type = file.toString("latin1", pos + 4, pos + 8);
    const body = file.subarray(pos + 8, pos + 8 + length);
    pos += 12 + length;
    if (type === "IHDR") {
      header = {
        width: body.readUInt32BE(0),
        height: body.readUInt32BE(4),
        depth: body[8],
        color: body[9],
        interlace: body[12],
      };
    } else if (type === "PLTE") palette = body;
    else if (type === "IDAT") parts.push(body);
    else if (type === "IEND") break;
  }
  if (!header || header.depth !== 8 || header.interlace !== 0) {
    throw new Error("only 8-bit non-interlaced PNG sources are supported");
  }
  const channels = { 0: 1, 2: 3, 3: 1, 4: 2, 6: 4 }[header.color];
  if (!channels) throw new Error("unsupported PNG colour type " + header.color);
  const { width, height } = header;
  const stride = width * channels;
  const raw = inflateSync(Buffer.concat(parts));
  const pixels = Buffer.alloc(stride * height);
  for (let y = 0; y < height; y++) {
    const filter = raw[y * (stride + 1)];
    const line = raw.subarray(y * (stride + 1) + 1, (y + 1) * (stride + 1));
    for (let x = 0; x < stride; x++) {
      const a = x >= channels ? pixels[y * stride + x - channels] : 0;
      const b = y > 0 ? pixels[(y - 1) * stride + x] : 0;
      const c = x >= channels && y > 0 ? pixels[(y - 1) * stride + x - channels] : 0;
      let add = 0;
      if (filter === 1) add = a;
      else if (filter === 2) add = b;
      else if (filter === 3) add = (a + b) >> 1;
      else if (filter === 4) {
        const p = a + b - c;
        const pa = Math.abs(p - a);
        const pb = Math.abs(p - b);
        const pc = Math.abs(p - c);
        add = pa <= pb && pa <= pc ? a : pb <= pc ? b : c;
      }
      pixels[y * stride + x] = (line[x] + add) & 0xff;
    }
  }
  const data = Buffer.alloc(width * height * 4);
  for (let i = 0; i < width * height; i++) {
    const s = i * channels;
    let rgba;
    if (header.color === 6) rgba = [pixels[s], pixels[s + 1], pixels[s + 2], pixels[s + 3]];
    else if (header.color === 2) rgba = [pixels[s], pixels[s + 1], pixels[s + 2], 255];
    else if (header.color === 0) rgba = [pixels[s], pixels[s], pixels[s], 255];
    else if (header.color === 4) rgba = [pixels[s], pixels[s], pixels[s], pixels[s + 1]];
    else rgba = [palette[pixels[s] * 3], palette[pixels[s] * 3 + 1], palette[pixels[s] * 3 + 2], 255];
    data.set(rgba, i * 4);
  }
  return { width, height, data };
}

function encode({ width, height, data }) {
  const rows = Buffer.alloc((width * 4 + 1) * height);
  for (let y = 0; y < height; y++) {
    data.copy(rows, y * (width * 4 + 1) + 1, y * width * 4, (y + 1) * width * 4);
  }
  const header = Buffer.alloc(13);
  header.writeUInt32BE(width, 0);
  header.writeUInt32BE(height, 4);
  header[8] = 8;
  header[9] = 6;
  return Buffer.concat([
    SIGNATURE,
    chunk("IHDR", header),
    chunk("IDAT", deflateSync(rows, { level: 9 })),
    chunk("IEND", Buffer.alloc(0)),
  ]);
}

/* ------------------------------------------------------------------ pixels */

/** Area-average resize (alpha-weighted, so a transparent edge does not bleed black). */
function resize(image, size) {
  const out = Buffer.alloc(size * size * 4);
  const scale = image.width / size;
  for (let y = 0; y < size; y++) {
    for (let x = 0; x < size; x++) {
      const x0 = x * scale;
      const x1 = x0 + scale;
      const y0 = y * scale;
      const y1 = y0 + scale;
      let r = 0, g = 0, b = 0, a = 0, weight = 0;
      for (let sy = Math.floor(y0); sy < Math.min(Math.ceil(y1), image.height); sy++) {
        const wy = Math.min(sy + 1, y1) - Math.max(sy, y0);
        for (let sx = Math.floor(x0); sx < Math.min(Math.ceil(x1), image.width); sx++) {
          const w = wy * (Math.min(sx + 1, x1) - Math.max(sx, x0));
          const i = (sy * image.width + sx) * 4;
          const alpha = image.data[i + 3] / 255;
          r += image.data[i] * alpha * w;
          g += image.data[i + 1] * alpha * w;
          b += image.data[i + 2] * alpha * w;
          a += alpha * w;
          weight += w;
        }
      }
      const o = (y * size + x) * 4;
      if (a > 0) {
        out[o] = Math.round(r / a);
        out[o + 1] = Math.round(g / a);
        out[o + 2] = Math.round(b / a);
      }
      out[o + 3] = Math.round((a / weight) * 255);
    }
  }
  return { width: size, height: size, data: out };
}

/** `top` centred on an opaque `size` square of the background colour. */
function onBackground(top, size) {
  const data = Buffer.alloc(size * size * 4);
  for (let i = 0; i < size * size; i++) data.set([...BACKGROUND, 255], i * 4);
  const offset = Math.floor((size - top.width) / 2);
  for (let y = 0; y < top.height; y++) {
    for (let x = 0; x < top.width; x++) {
      const s = (y * top.width + x) * 4;
      const d = ((y + offset) * size + x + offset) * 4;
      const alpha = top.data[s + 3] / 255;
      for (let c = 0; c < 3; c++) {
        data[d + c] = Math.round(top.data[s + c] * alpha + data[d + c] * (1 - alpha));
      }
    }
  }
  return { width: size, height: size, data };
}

/* ------------------------------------------------------------------ run */

const source = decode(readFileSync(SOURCE));
if (source.width !== 512 || source.height !== 512) {
  throw new Error(`expected a 512x512 source, got ${source.width}x${source.height}`);
}

mkdirSync(OUT, { recursive: true });
const write = (name, image) => {
  writeFileSync(join(OUT, name), encode(image));
  console.log("wrote shell/public/icons/" + name);
};

write("icon-192.png", resize(source, 192));
write("icon-512.png", source);
write("icon-512-maskable.png", onBackground(resize(source, Math.round(512 * 0.8)), 512));
write("apple-touch-icon-180.png", onBackground(resize(source, 180), 180));
