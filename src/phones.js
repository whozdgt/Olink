// Which picture goes with a phone. The pictures are our own Blender renders of
// a plain bar phone, a fold and a flip (not copies of real models), each in one
// colour per brand: src/assets/phones/<shape>-<brand>.webp.

// Model codes of folding phones, for phones whose name was changed by its owner.
const FOLD = ["peum00", "cph2499", "phn110", "cph2551", "cph2671", "pkh110", "pkh120", "cph2765", "plp110", "plp120"];
const FLIP = ["cph2437", "pgt110", "cph2519", "pht110"];

export function phonePicture({ name = "", model = "" } = {}) {
  const s = `${name} ${model}`.toLowerCase();
  const has = (list) => list.some((code) => s.includes(code));
  const brand = /realme|\brmx\d/.test(s) ? "realme" : /one\s?plus|\bnord\b/.test(s) ? "oneplus" : "oppo";
  const shape = /\bflip\b/.test(s) || has(FLIP) ? "flip" : /find\s?n\d?\b|oneplus open|\bfold\b/.test(s) || has(FOLD) ? "fold" : "bar";
  return { shape, brand, src: `./assets/phones/${shape}-${brand}.webp` };
}
