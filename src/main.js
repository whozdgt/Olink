// Frontend logic. Talks to the Rust backend through Tauri's invoke() and
// listens for "phone" events (QR, connected, battery, casting, apps,
// transfers, notifications, errors).
//
// Everything that comes from the phone (names, notification text, file
// names) is shown with textContent, never as HTML. Translated strings go
// through textContent too. The only markup inserted is the QR SVG, which
// our own backend generates, and <b> tags from the locale catalog, which
// i18n.js builds as elements (see applyDom).
//
// In a plain browser (no Tauri) the page shows sample data when opened with
// #demo (see demo.js), so the layout can be previewed.

import { applyDom, t, useLocale } from "./i18n.js";
import { COLOURS, choosePicture, forgetPicture, phonePicture, readPicture } from "./phones.js";

const tauri = window.__TAURI__;
const core = tauri?.core;

function uiLog(msg) {
  try { core?.invoke("ui_log", { msg: String(msg) }); } catch (_) {}
}
window.addEventListener("error", (e) => uiLog(`error: ${e.message} @ ${e.filename}:${e.lineno}`));
window.addEventListener("unhandledrejection", (e) => uiLog(`rejection: ${e.reason}`));

async function invoke(cmd, args) {
  if (!core) return (await import("./demo.js")).demo(cmd, args);
  return core.invoke(cmd, args);
}

const $ = (id) => document.getElementById(id);
const el = (tag, cls, text) => {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text !== undefined) e.textContent = text;
  return e;
};

// The web view's locale, used only when the backend didn't resolve one
// (#demo, or the settings call failed). Same rules as the Rust side.
function browserLanguage() {
  const tag = (navigator.language || "en").replace(/-/g, "_").toLowerCase().split(".")[0];
  if (!tag || tag === "c" || tag === "posix") return "en";
  if (tag === "zh" || tag.startsWith("zh_")) {
    const parts = tag.split("_");
    const traditional = parts.some((p) => p === "hant" || p === "tw" || p === "hk" || p === "mo");
    const simplified = tag === "zh" || parts.some((p) => p === "hans" || p === "cn" || p === "sg" || p === "chs");
    if (traditional && !simplified) return "en";
    return "zh-CN";
  }
  return "en";
}

function resolveLang(s) {
  const requested = s?.language || "system";
  if (requested === "en" || requested === "zh-CN") return requested;
  if (s?.effective_language === "en" || s?.effective_language === "zh-CN") return s.effective_language;
  return browserLanguage();
}

// ---- Toast ------------------------------------------------------------

function toast(msg, kind = "info") {
  const node = $("toast");
  node.textContent = msg;
  node.className = `toast toast--${kind}`;
  node.hidden = false;
  clearTimeout(toast._t);
  toast._t = setTimeout(() => (node.hidden = true), kind === "error" ? 7000 : 4000);
}
const errorText = (e) => String(e?.message ?? e).replace(/^Error:\s*/, "");
const fail = (e) => toast(errorText(e), "error");

// ---- Connection, battery, casting ---------------------------------------

let connected = false;
let pairedDevices = [];
let casting = false;
let peerLabel = "";
let batteryState = null;
let lastAddr = "";
let computerName = "";
// The first-start welcome was answered (kept so saving Settings doesn't undo it).
let setupDone = true;

// Skeletons (grey shapes where something is about to appear) show only while
// we're really waiting, and never for longer than this.
const SKELETON_MS = 8000;
let booting = true; // until the app has told us where things stand
let waiting = false; // just connected: battery and apps are on their way
let waitTimer = 0;

function setWaiting(on) {
  clearTimeout(waitTimer);
  waiting = on;
  if (on) waitTimer = setTimeout(() => { waiting = false; renderBattery(); renderApps(); }, SKELETON_MS);
}

// The connected phone, if it's one we have saved (the connection itself only
// tells us its address).
const currentPhone = () => pairedDevices.find((x) => x.peer_ip && x.peer_ip === peerLabel);

function renderPhone() {
  const phone = currentPhone();
  const name = phone?.name || t("phone.unnamed");
  $("phone-name").textContent = name;
  const box = $("conn");
  box.replaceChildren(el("span", connected ? "phone-name" : "", connected ? name : t("conn.off")));
  box.dataset.on = String(connected);
  box.title = connected && peerLabel ? t("conn.peer", { peer: peerLabel }) : "";
  $("phone-edit").disabled = !phone;
  $("picture-row").hidden = !(phone || pairedDevices.length);
  if (!connected) return;
  const img = $("phone-art");
  const { src, shape, photo } = phonePicture(phone);
  img.classList.toggle("is-photo", photo);
  if (img.getAttribute("src") === src) return;
  img.parentElement.classList.add("sk");
  img.parentElement.dataset.shape = shape;
  img.src = src;
}
$("phone-art").addEventListener("load", (e) => e.target.parentElement.classList.remove("sk"));

function setConnected(on, peer) {
  connected = on;
  peerLabel = peer || "";
  $("phone-loading").hidden = !booting || on;
  $("pair-panel").hidden = on || booting;
  $("screen-panel").hidden = !on;
  $("conn").hidden = booting;
  if (!on) {
    batteryState = null;
    setWaiting(false);
    setCasting(false);
  }
  for (const b of document.querySelectorAll("[data-send]")) b.disabled = !on;
  $("send-title").textContent = t(on ? "files.drop" : "files.offline");
  $("send-sub").textContent = t(on ? "files.drop_sub" : "files.offline_sub");
  $("send-box").classList.toggle("send--off", !on);
  renderPhone();
  renderBattery();
}

function renderBattery() {
  const b = $("battery");
  const loading = connected && waiting && !batteryState;
  b.hidden = !connected || !(batteryState || loading);
  b.classList.toggle("battery--loading", loading);
  $("battery-text").classList.toggle("sk", loading);
  if (loading) $("battery-text").textContent = "";
  if (!batteryState) return;
  const { level, charging } = batteryState;
  b.classList.toggle("battery--low", level <= 15 && !charging);
  b.classList.toggle("battery--charging", charging);
  b.style.setProperty("--level", `${Math.max(0, Math.min(100, level))}%`);
  $("battery-text").textContent = t("battery.level", { level });
  b.title = t(charging ? "battery.charging" : "battery.full", { level });
}

function setBattery(level, charging) {
  batteryState = { level, charging };
  renderBattery();
}

function setCasting(on) {
  casting = on;
  $("cast").textContent = t(on ? "screen.showing" : "screen.cast");
  $("cast").disabled = on;
  for (const b of $("apps").querySelectorAll("button")) b.disabled = on;
}

// ---- The gliding highlight -------------------------------------------------------

// In the bottom bar and in Settings, the highlight is a whole second copy of the
// row in the highlight's colours, seen through one pill-shaped window. Moving
// the window makes a single pill glide over every option on its way, and each
// icon and word changes colour exactly where the pill touches it.
function addGlide(row) {
  const glide = el("div", "glide");
  glide.setAttribute("aria-hidden", "true");
  glide.inert = true;
  for (const item of [...row.children]) {
    const copy = item.cloneNode(true);
    for (const input of copy.querySelectorAll("input")) input.remove();
    let node = copy;
    if (copy.tagName === "BUTTON") {
      node = el("div", copy.className);
      node.append(...copy.childNodes);
    }
    for (const n of [node, ...node.querySelectorAll("[id]")]) n.removeAttribute("id");
    glide.append(node);
  }
  row.append(glide);
  return glide;
}

// left/right: how far the pill is from each end of the row.
function moveGlide(glide, index, left, right) {
  const from = glide.dataset.at === undefined ? index : Number(glide.dataset.at);
  const steps = Math.abs(index - from);
  glide.dataset.at = index;
  glide.style.setProperty("--time", steps ? `${380 + 80 * steps}ms` : "0ms");
  // The edge in front leads and the one behind catches up, like a drop.
  glide.dataset.going = index >= from ? "right" : "left";
  glide.style.setProperty("--left", `${left}px`);
  glide.style.setProperty("--right", `${right}px`);
  glide.childNodes.forEach((n, i) => n.classList.toggle("is-on", i === index));
}

const nav = document.querySelector(".nav");
const navItems = [...nav.querySelectorAll(".nav__item")];
const navGlide = addGlide(nav);

// Only the picked pill shows its name, so the others all have one known width.
function glideNav() {
  const index = navItems.findIndex((b) => b.dataset.page === page);
  const item = getComputedStyle(navItems[0]);
  const step = parseFloat(item.paddingLeft) + parseFloat(item.paddingRight)
    + navItems[0].querySelector(".nav__icon").getBoundingClientRect().width + parseFloat(getComputedStyle(nav).columnGap);
  const end = parseFloat(getComputedStyle(nav).paddingLeft);
  moveGlide(navGlide, index, end + index * step, end + (navItems.length - 1 - index) * step);
}

// Closing a dialog hands focus back to whatever opened it. That's what a
// keyboard user needs; after a mouse click it would only leave a stray outline.
let usingKeys = false;
window.addEventListener("keydown", () => (usingKeys = true), true);
window.addEventListener("pointerdown", () => (usingKeys = false), true);
for (const dialog of document.querySelectorAll("dialog")) {
  dialog.addEventListener("close", () => {
    if (!usingKeys) document.activeElement?.blur();
  });
}

// ---- Pages -------------------------------------------------------------------

let page = "phone";
let unread = 0;

async function showPage(name) {
  if (name === "settings") {
    try {
      fillSettingsForm(await invoke("get_settings"));
    } catch (e) {
      fail(e);
      return;
    }
  }
  page = name;
  // The glass behind drifts to a new spot for each page (styles.css).
  document.body.dataset.page = name;
  for (const p of document.querySelectorAll(".page")) p.hidden = p.id !== `page-${name}`;
  for (const b of navItems) {
    if (b.dataset.page === name) b.setAttribute("aria-current", "page");
    else b.removeAttribute("aria-current");
  }
  if (name === "notifs") unread = 0;
  renderBadges();
  glideNav();
  glideChoices();
  document.querySelector(".main").scrollTop = 0;
}

function renderBadges() {
  const active = [...transferRows.values()].filter((r) => ["waiting", "sending", "receiving"].includes(r.payload?.state)).length;
  for (const [name, n] of [["files", active], ["notifs", unread]]) {
    // (twice each: in the bar, and in the highlight's copy of it)
    for (const badge of document.querySelectorAll(`[data-badge="${name}"]`)) {
      badge.hidden = !n;
      badge.textContent = n;
    }
  }
  $("transfers-empty").hidden = transferRows.size > 0;
  $("notifs-empty").hidden = $("notifs").children.length > 0;
}

for (const b of navItems) b.addEventListener("click", () => showPage(b.dataset.page));

// ---- App picker -----------------------------------------------------------

let apps = [];

// "com.instagram.android" → "Instagram" when the phone hasn't told us a name.
function guessName(pkg) {
  const parts = pkg.split(".").filter((p) => !["com", "org", "android", "app", "net", "www"].includes(p));
  const word = parts[parts.length - 1] || pkg;
  return word.charAt(0).toUpperCase() + word.slice(1);
}
const appName = (a) => a.name || guessName(a.pkg);

function appTile(a) {
  const b = el("button", "tile");
  b.type = "button";
  b.title = t("apps.show", { name: appName(a), pkg: a.pkg });
  b.disabled = casting;
  // Icons are data: URLs the backend checked and re-encoded (WebP/PNG/JPEG).
  if (a.icon && a.icon.startsWith("data:image/")) {
    const img = el("img", "tile__icon");
    img.src = a.icon;
    img.alt = "";
    img.loading = "lazy";
    b.appendChild(img);
  } else {
    b.appendChild(el("span", "tile__icon tile__icon--none")); // the phone sent no picture
  }
  b.appendChild(el("span", "tile__name", appName(a)));
  b.addEventListener("click", () => castApp(a));
  return b;
}

function renderApps() {
  const box = $("apps");
  const q = $("app-search").value.trim().toLowerCase();
  const match = (a) => !q || appName(a).toLowerCase().includes(q) || a.pkg.toLowerCase().includes(q);
  box.replaceChildren();
  // The full list, with the phone's own icons, comes a moment after connecting.
  const loading = waiting && !apps.some((a) => a.icon);
  box.setAttribute("aria-busy", String(loading));
  $("app-search").disabled = loading;
  if (loading) {
    const grid = el("div", "apps__grid");
    for (let i = 0; i < 14; i++) {
      const tile = el("div", "tile tile--loading");
      tile.append(el("span", "tile__icon sk"), el("span", "sk sk--label"));
      grid.appendChild(tile);
    }
    box.append(el("span", "sr", t("apps.waiting")), grid);
    return;
  }
  if (!apps.length) {
    box.appendChild(el("p", "empty", t("apps.waiting")));
    return;
  }
  const recent = apps.filter((a) => a.recent && match(a));
  const rest = apps.filter((a) => !a.recent && match(a));
  if (!recent.length && !rest.length) {
    box.appendChild(el("p", "empty", t("apps.none", { query: $("app-search").value.trim() })));
    return;
  }
  const group = (title, list) => {
    if (!list.length) return;
    box.appendChild(el("h4", "apps__group", title));
    const grid = el("div", "apps__grid");
    for (const a of list) grid.appendChild(appTile(a));
    box.appendChild(grid);
  };
  group(t("apps.recent"), recent);
  group(t(recent.length ? "apps.all" : "apps.apps"), rest);
}

async function castApp(a) {
  try {
    await invoke("start_cast", { app: a.pkg });
    toast(t("apps.asking", { name: appName(a) }));
  } catch (e) {
    fail(e);
  }
}

// ---- Notifications --------------------------------------------------------

const MAX_NOTIFS = 20;
function addNotification({ app, title, text }) {
  const li = el("li", "notif");
  const head = el("div", "notif__head");
  head.append(
    el("span", "notif__app", app),
    el("span", "notif__time", new Date().toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })),
  );
  li.append(head, el("div", "notif__title", title), el("div", "notif__text", text));
  const ul = $("notifs");
  ul.prepend(li);
  while (ul.children.length > MAX_NOTIFS) ul.lastChild.remove();
  if (page !== "notifs") unread = Math.min(MAX_NOTIFS, unread + 1);
  renderBadges();
}

// ---- Transfers -------------------------------------------------------------

function fmtBytes(n) {
  if (n < 1024) return `${n} B`;
  const units = ["KB", "MB", "GB"];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
  return `${v < 10 ? v.toFixed(1) : Math.round(v)} ${units[i]}`;
}

// One row per transfer, updated in place as events arrive (keyed by id).
const MAX_TRANSFERS = 12;
const transferRows = new Map();
function onTransfer(transfer, opts = {}) {
  let row = transferRows.get(transfer.id);
  if (!row) {
    const li = el("li", "transfer");
    const dir = el("span", "transfer__dir");
    dir.setAttribute("aria-hidden", "true");
    const body = el("div", "transfer__body");
    const name = el("div", "transfer__name");
    const state = el("div", "transfer__state");
    const bar = el("div", "transfer__bar");
    const fill = el("div", "transfer__fill");
    bar.appendChild(fill);
    body.append(name, state, bar);
    const cancel = el("button", "btn btn--small transfer__cancel", t("transfer.cancel"));
    cancel.type = "button";
    cancel.addEventListener("click", async () => {
      cancel.disabled = true;
      try {
        await invoke("cancel_transfer", { id: transfer.id });
      } catch (e) {
        fail(e);
        cancel.disabled = false;
      }
    });
    li.append(dir, body, cancel);
    row = { li, dir, name, state, bar, fill, cancel };
    transferRows.set(transfer.id, row);
    const ul = $("transfers");
    ul.prepend(li);
    while (ul.children.length > MAX_TRANSFERS) {
      const last = ul.lastChild;
      for (const [id, r] of transferRows) if (r.li === last) transferRows.delete(id);
      last.remove();
    }
  }
  row.payload = transfer;
  const files = transfer.files || [];
  row.dir.textContent = transfer.outgoing ? "↑" : "↓";
  row.li.title = t(transfer.outgoing ? "transfer.to" : "transfer.from", { files: files.join("\n") });
  row.name.textContent = files.length > 1 ? t("transfer.more", { name: files[0], count: files.length - 1 }) : files[0] || t("transfer.files");
  const pct = transfer.bytes > 0 ? Math.min(100, Math.round((transfer.done / transfer.bytes) * 100)) : 0;
  const size = fmtBytes(transfer.bytes);
  const stateText = {
    waiting: t("transfer.waiting", { size }),
    sending: t("transfer.sending", { pct, size }),
    receiving: t("transfer.receiving", { pct, size }),
    done: t(transfer.outgoing ? "transfer.sent" : "transfer.saved", { size }),
    failed: t(transfer.outgoing ? "transfer.not_sent" : "transfer.not_saved"),
  }[transfer.state] || transfer.state;
  row.state.textContent = stateText;
  row.cancel.textContent = t("transfer.cancel");
  row.li.dataset.state = transfer.state;
  row.bar.hidden = !(transfer.state === "sending" || transfer.state === "receiving");
  // Transfers to the phone can be stopped from here (the phone can stop any).
  row.cancel.hidden = !(transfer.outgoing && (transfer.state === "waiting" || transfer.state === "sending"));
  row.fill.style.width = `${pct}%`;
  renderBadges();
  if (opts.quiet) return;
  if (transfer.state === "done") toast(t(transfer.outgoing ? "transfer.toast_sent" : "transfer.toast_received"));
  if (transfer.state === "failed") toast(stateText, "error");
}

// ---- Events ------------------------------------------------------------------

function renderPairedDevices() {
  const box = $("saved-devices-box");
  const ul = $("saved-devices");
  if (!box || !ul) return;
  ul.replaceChildren();
  const firstPair = pairedDevices.length === 0;
  if (box.hidden !== firstPair) $("pair-more").open = firstPair;
  box.hidden = firstPair;
  $("pair-more").querySelector("summary").textContent = t(firstPair ? "pair.title" : "pair.add");
  for (const d of pairedDevices) {
    const li = el("li", "saved-device");
    const info = el("div", "saved-device__info");
    const head = el("div", "saved-device__head");
    head.appendChild(el("span", "saved-device__name phone-name", d.name || t("pair.ask.unknown")));
    if (d.primary) {
      head.appendChild(el("span", "tag", t("pair.main_badge")));
    }
    const metaParts = [];
    if (!d.name && d.model) metaParts.push(d.model);
    if (d.peer_ip) metaParts.push(d.peer_ip);
    info.append(head, el("div", "saved-device__meta", metaParts.join(" · ")));

    const actions = el("div", "saved-device__actions");
    if (d.peer_ip) {
      const connBtn = el("button", "btn btn--small btn--primary", t("pair.connect"));
      connBtn.type = "button";
      connBtn.addEventListener("click", async () => {
        connBtn.disabled = true;
        try {
          connBtn.textContent = t("pair.connecting");
          await invoke("connect_device", { deviceId: d.device_id });
        } catch (e) {
          fail(e);
        } finally {
          connBtn.textContent = t("pair.connect");
          connBtn.disabled = false;
        }
      });
      actions.appendChild(connBtn);
    }
    if (!d.primary) {
      const mainBtn = el("button", "btn btn--small", t("pair.set_main"));
      mainBtn.type = "button";
      mainBtn.addEventListener("click", async () => {
        try {
          await invoke("set_primary_device", { deviceId: d.device_id });
        } catch (e) {
          fail(e);
        }
      });
      actions.appendChild(mainBtn);
    }
    const forgetBtn = el("button", "btn btn--small", t("pair.forget"));
    forgetBtn.type = "button";
    forgetBtn.addEventListener("click", async () => {
      try {
        await invoke("forget_device", { deviceId: d.device_id });
        forgetPicture(d.device_id);
      } catch (e) {
        fail(e);
      }
    });
    actions.appendChild(forgetBtn);

    const art = el("button", "saved-device__art");
    art.type = "button";
    art.title = t("picture.change");
    art.setAttribute("aria-label", t("picture.change"));
    art.addEventListener("click", () => openPicture(d));
    const img = el("img");
    const picture = phonePicture(d);
    img.src = picture.src;
    img.alt = "";
    img.classList.toggle("is-photo", picture.photo);
    art.append(img);
    li.append(art, info, actions);
    ul.appendChild(li);
  }
}

// ---- A phone's picture: a colour of our render, or the user's own ---------------

let pictureOf = null;

function renderPicture() {
  const { src, colour, shape, photo } = phonePicture(pictureOf);
  $("picture-preview").src = src;
  $("picture-preview").classList.toggle("is-photo", photo);
  $("picture-colours").replaceChildren(...COLOURS.map((c) => {
    const label = el("label", "swatch");
    label.title = t(`picture.colours.${c}`);
    const input = el("input");
    input.type = "radio";
    input.name = "phone_colour";
    input.value = c;
    input.checked = c === colour;
    input.setAttribute("aria-label", label.title);
    const img = el("img");
    img.src = `./assets/phones/${shape}-${c}.webp`;
    img.alt = "";
    label.append(input, img);
    return label;
  }));
}

function savePicture(choice) {
  try {
    choosePicture(pictureOf.device_id, choice);
  } catch (e) {
    uiLog(`picture: ${e}`);
    toast(t("picture.not_saved"), "error");
  }
  $("picture-preview").src = phonePicture(pictureOf).src;
  $("picture-preview").classList.toggle("is-photo", phonePicture(pictureOf).photo);
  renderPhone();
  renderPairedDevices();
}

function openPicture(phone) {
  if (!phone) return;
  pictureOf = phone;
  renderPicture();
  $("picture").showModal();
}

$("phone-edit").addEventListener("click", () => openPicture(currentPhone()));
$("picture-open").addEventListener("click", () => openPicture(currentPhone() || pairedDevices[0]));
$("picture-colours").addEventListener("change", (e) => savePicture({ colour: e.target.value }));
$("picture-choose").addEventListener("click", () => $("picture-file").click());
$("picture-file").addEventListener("change", async (e) => {
  const file = e.target.files[0];
  e.target.value = ""; // so the same file can be picked again
  if (!file) return;
  let picture;
  try {
    picture = await readPicture(file);
  } catch (err) {
    uiLog(`picture: ${err}`);
    toast(t("picture.unreadable"), "error");
    return;
  }
  savePicture(picture);
  renderPicture();
});

function onEvent(ev) {
  switch (ev.kind) {
    case "qr":
      // SVG generated by our own backend (qrcode crate), not by the phone.
      $("fatal").hidden = true;
      $("fatal").textContent = "";
      $("qr").innerHTML = ev.svg;
      lastAddr = ev.addr || "";
      $("addr").textContent = t("pair.addr", { addr: lastAddr });
      break;
    case "connected":
      $("fatal").hidden = true;
      $("fatal").textContent = "";
      setWaiting(true);
      setConnected(true, ev.peer);
      renderApps();
      toast(t("toast.connected"));
      break;
    case "disconnected":
      setConnected(false);
      toast(t("toast.disconnected"));
      break;
    case "battery":
      setBattery(ev.level, ev.charging);
      break;
    case "casting":
      setCasting(ev.on);
      break;
    case "notification":
      addNotification(ev);
      break;
    case "apps":
      apps = ev.apps || [];
      renderApps();
      break;
    case "transfer":
      onTransfer(ev);
      break;
    case "error":
      toast(ev.msg, "error");
      break;
    case "fatal":
      $("fatal").textContent = ev.msg;
      $("fatal").hidden = false;
      break;
    case "pair_request":
      askPairing(ev);
      break;
    case "pair_request_done":
      if (pairAsk && pairAsk.id === ev.id) closePairAsk();
      if (!ev.allowed) toast(t("pair.ask.denied"));
      break;
    case "paired_devices":
      pairedDevices = ev.devices || [];
      renderPairedDevices();
      renderPhone();
      break;
  }
}

// ---- Pairing approval --------------------------------------------------------------

// A phone finished the pairing handshake; nothing is saved until the user
// allows it here (the backend times out after 20 s and treats that as "no").
let pairAsk = null;

function askPairing({ id, name, model, addr }) {
  closePairAsk();
  let left = 20;
  const render = () => {
    $("pair-ask-name").textContent = name || t("pair.ask.unknown");
    const parts = [];
    if (model) parts.push(t("pair.ask.model", { model }));
    if (addr) parts.push(t("pair.ask.at", { addr }));
    $("pair-ask-meta").textContent = parts.join(" · ");
    $("pair-ask-timer").textContent = t("pair.ask.timer", { seconds: left });
  };
  render();
  pairAsk = {
    id,
    render,
    timer: setInterval(() => { left = Math.max(0, left - 1); render(); }, 1000),
  };
  $("pair-ask").showModal();
  $("pair-deny").focus(); // the safe choice is the default
}

function closePairAsk() {
  if (!pairAsk) return;
  clearInterval(pairAsk.timer);
  pairAsk = null;
  if ($("pair-ask").open) $("pair-ask").close();
}

async function answerPairing(allow) {
  if (!pairAsk) return;
  const { id } = pairAsk;
  closePairAsk();
  try {
    await invoke("answer_pairing", { id, allow });
    if (allow) toast(t("pair.ask.allowed"));
  } catch (e) {
    fail(e);
  }
}

$("pair-allow").addEventListener("click", () => answerPairing(true));
$("pair-deny").addEventListener("click", () => answerPairing(false));
// Escape closes the dialog: that's a "no".
$("pair-ask").addEventListener("cancel", (e) => {
  e.preventDefault();
  answerPairing(false);
});

// ---- Actions -------------------------------------------------------------------

$("cast").addEventListener("click", async () => {
  try {
    await invoke("start_cast", { app: null });
    toast(t("screen.asking"));
  } catch (e) {
    fail(e);
  }
});

$("app-search").addEventListener("input", renderApps);

for (const b of document.querySelectorAll("[data-send]")) {
  b.addEventListener("click", async () => {
    try {
      await invoke("pick_files_to_send", { folders: b.dataset.send === "folder" });
    } catch (e) {
      fail(e);
    }
  });
}

$("open-received").addEventListener("click", async () => {
  try {
    await invoke("open_received_folder");
  } catch (e) {
    fail(e);
  }
});

// ---- Settings ----------------------------------------------------------------------

const settingsForm = $("settings-form");
// Enter in the name field must not reload the page.
settingsForm.addEventListener("submit", (e) => e.preventDefault());

// Side-by-side choices glide the same way.
const choices = [...document.querySelectorAll(".seg")].map((row) => {
  const labels = [...row.children];
  return { row, labels, glide: addGlide(row) };
});
function glideChoices() {
  for (const { row, labels, glide } of choices) {
    const index = labels.findIndex((l) => l.querySelector("input").checked);
    if (index < 0 || !row.offsetWidth) continue; // nothing picked, or the page isn't showing
    const l = labels[index];
    moveGlide(glide, index, l.offsetLeft, row.clientWidth - l.offsetLeft - l.offsetWidth);
  }
}
window.addEventListener("resize", glideChoices);
$("cast-audio-gain").addEventListener("input", updateAudioGainValue);

function updateAudioGainValue() {
  $("audio-gain-value").value = `${settingsForm.elements.cast_audio_gain.value}%`;
}

// The one line under a choice says what the picked option means.
function renderSettingsHints() {
  const f = settingsForm.elements;
  $("quality-hint").textContent = t(`settings.quality.${f.cast_quality.value || "balanced"}_hint`);
  updateAudioGainValue();
  $("scroll-hint").textContent = t(`settings.scroll.${f.scroll_mode.value || "swipe"}_hint`);
  // Both need the shared clipboard.
  f.copy_screenshots.disabled = f.copy_received_pictures.disabled = !f.share_clipboard.checked;
}

function readSettingsForm() {
  const f = settingsForm.elements;
  return {
    cast_quality: f.cast_quality.value,
    cast_audio_gain: f.cast_audio_gain.valueAsNumber,
    scroll_mode: f.scroll_mode.value,
    desktop_notifications: f.desktop_notifications.checked,
    share_clipboard: f.share_clipboard.checked,
    copy_screenshots: f.copy_screenshots.checked,
    copy_received_pictures: f.copy_received_pictures.checked,
    start_on_login: f.start_on_login.checked,
    theme: f.theme.value || "system",
    backdrop: f.backdrop.value || "glass",
    pc_name: f.pc_name.value.trim(),
    language: f.language.value || "system",
    setup_done: setupDone,
  };
}

function fillSettingsForm(s) {
  const f = settingsForm.elements;
  f.cast_quality.value = s.cast_quality;
  f.cast_audio_gain.value = s.cast_audio_gain ?? 100;
  f.scroll_mode.value = s.scroll_mode;
  f.desktop_notifications.checked = !!s.desktop_notifications;
  f.share_clipboard.checked = !!s.share_clipboard;
  f.copy_screenshots.checked = !!s.copy_screenshots;
  f.copy_received_pictures.checked = !!s.copy_received_pictures;
  f.start_on_login.checked = !!s.start_on_login;
  f.theme.value = s.theme || "system";
  f.backdrop.value = s.backdrop || "glass";
  f.pc_name.value = s.pc_name || "";
  f.language.value = s.language || "system";
  computerName = s.computer_name || "";
  setupDone = !!s.setup_done;
  f.pc_name.placeholder = computerName;
  renderSettingsHints();
}

// Settings → Look: "system" leaves it to prefers-color-scheme; the other
// two force a theme (styles.css keys on <html data-theme>). The background
// (glass or plain) is separate: <html data-bg>.
function applyTheme(theme, backdrop) {
  const root = document.documentElement;
  root.dataset.bg = backdrop === "plain" ? "plain" : "glass";
  if (theme === "midnight" || theme === "classic") root.dataset.theme = theme;
  else delete root.dataset.theme;
}

// ---- First start: choose the language ----------------------------------------------

// Shown once (until answered). Picking a language switches the page at once;
// Continue (or Esc) saves it.
function showWelcome(settings) {
  const dlg = $("welcome");
  const form = dlg.querySelector("form");
  const choice = () => form.elements.welcome_language.value || "system";
  form.elements.welcome_language.value = settings.language || "system";
  form.addEventListener("change", async () => {
    await useLocale(resolveLang({ ...settings, language: choice() }));
    refreshDynamic();
  });
  dlg.addEventListener("close", async () => {
    try {
      const fresh = (await invoke("get_settings")) || settings;
      await invoke("set_settings", { settings: { ...fresh, language: choice(), setup_done: true } });
      setupDone = true;
      await applyLanguage((await invoke("get_settings")) || { ...fresh, language: choice() });
    } catch (e) {
      fail(e);
    }
  }, { once: true });
  dlg.showModal();
  dlg.querySelector("button").focus();
}

async function applyLanguage(s) {
  await useLocale(resolveLang(s));
  refreshDynamic();
}

settingsForm.addEventListener("change", async () => {
  const form = readSettingsForm();
  applyTheme(form.theme, form.backdrop);
  glideChoices();
  renderSettingsHints();
  try {
    await invoke("set_settings", { settings: form });
    const fresh = await invoke("get_settings");
    if (fresh) await applyLanguage(fresh);
  } catch (e) {
    fail(e);
  }
});

function renderDrop() {
  $("drop-title").textContent = connected ? t("drop.title") : t("drop.need_title");
  $("drop-sub").textContent = connected ? t("drop.sub") : t("drop.need_sub");
  $("drop").classList.toggle("drop--off", !connected);
}

// Static catalog text, then anything built in JS (so a language change
// updates the open window, including rows already on screen).
function refreshDynamic() {
  applyDom();
  setConnected(connected, peerLabel);
  setCasting(casting);
  if (batteryState) setBattery(batteryState.level, batteryState.charging);
  renderApps();
  for (const row of transferRows.values()) {
    if (row.payload) onTransfer(row.payload, { quiet: true });
  }
  if (lastAddr) $("addr").textContent = t("pair.addr", { addr: lastAddr });
  renderPairedDevices();
  renderSettingsHints();
  renderBadges();
  glideNav();
  glideChoices();
  if (pairAsk) pairAsk.render();
  if (pictureOf && $("picture").open) renderPicture();
  if ($("pc-name")) $("pc-name").placeholder = computerName;
  renderDrop();
}

// ---- Drag and drop ---------------------------------------------------------------------

// The backend gets the dropped paths from the window event and sends them;
// the page only shows the overlay.
function setupDrop() {
  const wv = tauri?.webview?.getCurrentWebview?.();
  if (!wv) return;
  wv.onDragDropEvent((e) => {
    const type = e.payload.type;
    if (type === "enter") {
      renderDrop();
      $("drop").hidden = false;
    } else if (type === "leave" || type === "drop") {
      $("drop").hidden = true;
    }
  });
}

(async function init() {
  let settings = null;
  try {
    settings = await invoke("get_settings");
  } catch (_) {}
  if (settings) {
    applyTheme(settings.theme, settings.backdrop);
    computerName = settings.computer_name || "";
  }
  try {
    await useLocale(resolveLang(settings));
  } catch (e) {
    uiLog(`i18n: ${e}`);
  }
  refreshDynamic();
  showPage("phone");
  if (settings) setupDone = !!settings.setup_done;
  if (settings && !settings.setup_done) showWelcome(settings);
  setupDrop();
  if (tauri?.event) {
    await tauri.event.listen("phone", (e) => onEvent(e.payload));
  }
  try {
    for (const ev of await invoke("phone_state")) onEvent(ev);
  } finally {
    booting = false;
    setConnected(connected, peerLabel);
  }
})();
