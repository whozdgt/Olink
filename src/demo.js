// Sample data for looking at the page in a plain browser (see UI.md). Never
// loaded in the app. The apps and their icons are made up.
import { t } from "./i18n.js";

const mode = location.hash;
const FILL = 'fill="#fff"';
const LINE = 'fill="none" stroke="#fff" stroke-width="5" stroke-linecap="round" stroke-linejoin="round"';
const icon = (a, b, glyph) => "data:image/svg+xml," + encodeURIComponent(
  `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 96 96"><defs><linearGradient id="g" x2=".6" y2="1"><stop stop-color="${a}"/><stop offset="1" stop-color="${b}"/></linearGradient></defs><rect width="96" height="96" rx="26" fill="url(#g)"/>${glyph}</svg>`);
const APPS = [
  ["Chats", 1, "#2fd18b", "#0a8f6a", `<path ${FILL} d="M26 30h44a8 8 0 0 1 8 8v20a8 8 0 0 1-8 8H48L34 77V66h-8a8 8 0 0 1-8-8V38a8 8 0 0 1 8-8Z"/>`],
  ["Tunes", 1, "#ff7a59", "#e0265e", `<path ${LINE} d="M30 40v16M42 28v40M54 36v24M66 44v8"/>`],
  ["Browser", 0, "#58b4ff", "#2459e6", `<g ${LINE}><circle cx="48" cy="48" r="23"/><path d="M25 48h46M48 25c13 14 13 32 0 46M48 25c-13 14-13 32 0 46"/></g>`],
  ["Camera", 0, "#8d99ae", "#3b4458", `<g ${LINE}><circle cx="48" cy="51" r="13"/><path d="M24 36h11l5-8h16l5 8h11v34H24Z"/></g>`],
  ["Clock", 0, "#3a3f4c", "#12141a", `<g ${LINE}><circle cx="48" cy="48" r="23"/><path d="M48 34v14l10 7"/></g>`],
  ["Diary", 0, "#ff9d5c", "#ef5a3c", `<g ${LINE}><path d="M27 31h42v40H27ZM27 44h42M38 25v10M58 25v10"/></g>`],
  ["Mail", 0, "#7aa2ff", "#4a4fe0", `<g ${LINE}><path d="M24 33h48v32H24ZM25 35l23 18 23-18"/></g>`],
  ["Maps", 0, "#5fd6a0", "#1f9fb8", `<path ${FILL} fill-rule="evenodd" d="M48 22a19 19 0 0 1 19 19c0 14-19 33-19 33S29 55 29 41a19 19 0 0 1 19-19Zm0 12a7 7 0 1 0 0 14 7 7 0 0 0 0-14Z"/>`],
  ["Notes", 0, "#ffd45c", "#f2a516", `<path ${LINE} d="M30 34h36M30 48h36M30 62h20"/>`],
  ["Photos", 0, "#c58bff", "#7a3fe0", `<path ${FILL} d="M22 68l18-24 12 15 8-9 14 18Z"/><circle ${FILL} cx="62" cy="34" r="6"/>`],
  ["Wallet", 0, "#44c9d9", "#14748f", `<g ${LINE}><path d="M25 35h46v33H25ZM25 35l32-9v9M59 51h12"/></g>`],
  ["Weather", 0, "#7fd0ff", "#3f8df0", `<circle cx="60" cy="37" r="11" fill="#ffe08a"/><path ${FILL} d="M34 68a12 12 0 0 1-1-24 16 16 0 0 1 30 4 10 10 0 0 1 0 20Z"/>`],
];

let settings = {
  cast_quality: "balanced",
  cast_audio_gain: 100,
  scroll_mode: "swipe",
  desktop_notifications: true,
  share_clipboard: true,
  copy_screenshots: true,
  copy_received_pictures: true,
  start_on_login: true,
  theme: "system",
  backdrop: "glass",
  pc_name: "",
  language: "system",
  setup_done: true,
  computer_name: "my-computer",
};

export function demo(cmd, args) {
  if (cmd === "get_settings") return { ...settings };
  if (cmd === "set_settings") {
    settings = { ...settings, ...args.settings };
    return null;
  }
  if (cmd === "phone_state") {
    if (!mode.startsWith("#demo")) return [];
    const devices = { kind: "paired_devices", devices: [
      { device_id: "0A1B2C3D4E5F", name: "Find X9 Ultra", model: "", peer_ip: "192.168.1.20", primary: true },
      { device_id: "0A1B2C3D4E60", name: "OnePlus Nord", model: "", peer_ip: "192.168.1.31", primary: false },
    ] };
    if (mode === "#demo-off") return [devices];
    if (mode === "#demo-loading") return [devices, { kind: "connected", peer: "192.168.1.20" }];
    return [
      devices,
      { kind: "connected", peer: "192.168.1.20" },
      { kind: "battery", level: 82, charging: true },
      { kind: "apps", apps: APPS.map(([name, recent, a, b, glyph]) => ({ pkg: `com.example.${name.toLowerCase()}`, name, icon: icon(a, b, glyph), recent: !!recent })) },
      { kind: "transfer", id: "1", outgoing: true, state: "sending", files: ["holiday-video.mp4"], bytes: 734003200, done: 301989888 },
      { kind: "transfer", id: "2", outgoing: false, state: "done", files: ["IMG_2041.jpg", "IMG_2042.jpg", "IMG_2043.jpg"], bytes: 9437184, done: 9437184 },
      { kind: "notification", app: "Chats", title: "Sam", text: "Are you still coming tonight?" },
      { kind: "notification", app: "Diary", title: "Dentist", text: "Tomorrow at 09:30" },
    ];
  }
  if (["start_cast", "pick_files_to_send", "open_received_folder"].includes(cmd)) throw new Error(t("demo.need_app"));
  return null;
}
