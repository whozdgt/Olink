// Which picture goes with a phone: one the user chose, or one of our own
// Blender renders of a plain bar phone, a fold and a flip (not copies of real
// models) in a few colours: src/assets/phones/<shape>-<colour>.webp.

// Model codes of folding phones, for phones whose name was changed by its owner.
const FOLD = ["peum00", "cph2499", "phn110", "cph2551", "cph2671", "pkh110", "pkh120", "cph2765", "plp110", "plp120"];
const FLIP = ["cph2437", "pgt110", "cph2519", "pht110"];

export const COLOURS = ["green", "red", "amber", "orange"];

// What the user chose, per phone, kept in this window's own storage on this
// computer: { colour } or { image: "data:image/…" }.
const key = (id) => `olink.picture.${id}`;
function chosen(id) {
  try {
    return JSON.parse(localStorage.getItem(key(id))) || {};
  } catch (_) {
    return {};
  }
}
export const choosePicture = (id, choice) => localStorage.setItem(key(id), JSON.stringify(choice));
export function forgetPicture(id) {
  try { localStorage.removeItem(key(id)); } catch (_) {}
}

export function phonePicture({ device_id = "", name = "", model = "" } = {}) {
  const s = `${name} ${model}`.toLowerCase();
  const has = (list) => list.some((code) => s.includes(code));
  const brandColour = /realme|\brmx\d/.test(s) ? "amber" : /one\s?plus|\bnord\b/.test(s) ? "red" : "green";
  const shape = /\bflip\b/.test(s) || has(FLIP) ? "flip" : /find\s?n\d?\b|oneplus open|\bfold\b/.test(s) || has(FOLD) ? "fold" : "bar";
  const pick = device_id ? chosen(device_id) : {};
  if (typeof pick.image === "string" && pick.image.startsWith("data:image/")) return { shape, colour: "", src: pick.image, photo: !!pick.photo };
  const colour = COLOURS.includes(pick.colour) ? pick.colour : brandColour;
  return { shape, colour, src: `./assets/phones/${shape}-${colour}.webp`, photo: false };
}

// A picture file → a small data: URL. Empty space around a cut-out phone is
// trimmed; `photo` says the picture has a background (shown with round corners).
const MAX_SIDE = 600;
export async function readPicture(file) {
  const bmp = await createImageBitmap(file);
  const draw = (sx, sy, sw, sh) => {
    const k = Math.min(1, MAX_SIDE / Math.max(sw, sh));
    const c = document.createElement("canvas");
    c.width = Math.max(1, Math.round(sw * k));
    c.height = Math.max(1, Math.round(sh * k));
    const ctx = c.getContext("2d", { willReadFrequently: true });
    ctx.imageSmoothingQuality = "high";
    ctx.drawImage(bmp, sx, sy, sw, sh, 0, 0, c.width, c.height);
    return { c, ctx, k };
  };
  const { c, ctx, k } = draw(0, 0, bmp.width, bmp.height);
  const { data } = ctx.getImageData(0, 0, c.width, c.height);
  let [x0, y0, x1, y1, clear] = [c.width, c.height, -1, -1, 0];
  for (let i = 3, p = 0; i < data.length; i += 4, p++) {
    if (data[i] < 12) { clear++; continue; }
    const x = p % c.width;
    const y = (p - x) / c.width;
    x0 = Math.min(x0, x); x1 = Math.max(x1, x); y0 = Math.min(y0, y); y1 = Math.max(y1, y);
  }
  if (x1 < 0) throw new Error("empty picture");
  if (clear < c.width * c.height * 0.02) return { image: c.toDataURL("image/jpeg", 0.88), photo: true };
  return { image: draw(x0 / k, y0 / k, (x1 - x0 + 1) / k, (y1 - y0 + 1) / k).c.toDataURL("image/webp", 0.88), photo: false };
}
