# The app's UI: what to know before changing it

The window is a plain web page in Tauri's web view (WebKitGTK on Linux). No
framework, no build step, no bundler: what's in `src/` is what runs.

| File | What it is |
|---|---|
| `src/index.html` | A bar at the bottom and four pages, one shown at a time: Phone (the connected phone and its apps, or saved phones and the pairing QR code), Files, Notifications, Settings. Also the first-start and pairing dialogs, the drop overlay and the toast. Static text is marked with `data-i18n` |
| `src/main.js` | All behaviour (ES module) |
| `src/phones.js` | Picks the picture for a phone: the user's own (kept in the window's `localStorage`, never sent anywhere), or a bar, fold or flip shape from its name and model code, in a colour the user picked or one per brand (`src/assets/phones/`, our own Blender renders of generic phones, not copies of real models) |
| `src/demo.js` | Sample data for the browser preview; the app never loads it. Its apps and icons are made up |
| `src/i18n.js` | Loads `src/locales/<lang>.json` and fills the page. `t(key, vars)` for text built in script |
| `src/locales/` | i18next JSON catalogs (`en`, `zh-CN`). The Rust backend embeds the same files. See `src/locales/README.md` |
| `src/styles.css` | All styling, in the design language of [Streamline](https://github.com/whozdgt/streamline): CSS variables on `:root` are the dark **Midnight** theme, and `prefers-color-scheme: light` swaps in **Classic** |
| `src/assets/` | The logo: `olink.svg` (the full name, for 128 px and up) and `olink-mark.svg` (just the O, for small sizes: the top bar, the tray). The files in `src-tauri/icons` are made from these two. `glass-midnight.webp` and `glass-classic.webp` are the Liquid glass backgrounds |
| `src/fonts/` | TeX Gyre Heros Bold for the phone's name, and optionally Inter (falls back to the system UI font). See `src/fonts/README.md` |

Preview it in any browser without the app: serve `src/` (for example
`python3 -m http.server -d src`) and open `index.html#demo`, which fills the
page with sample data (connected phone, apps, transfers, notifications).
`#demo-off` shows saved phones with none connected, `#demo-loading` the
skeletons.
Without `#demo` it shows the "Connect your phone" state. In the browser,
Follow system uses the browser's language; in the app it uses the locale
the backend resolved.

## Rules the page must keep

- **No inline scripts, no external resources.** The Content-Security-Policy
  (`src-tauri/tauri.conf.json`) allows scripts and styles only from the app
  itself, images from itself and `data:`. So: no `<script>` blocks or
  `onclick=` attributes, no CDNs, no web fonts from the internet, no
  remote images. Inline `style=` attributes are allowed.
- **Phone text is shown as text, never as HTML.** Notification text, app
  names, file names and the phone's name come from the phone (and partly
  from anyone who can message the phone). Use `textContent` / the `el()`
  helper, never `innerHTML`. The only `innerHTML` is the QR SVG, which the
  app generates itself. Translated strings follow the same rule: `t()`
  returns text. A catalog string may contain `<b>…</b>` only; `i18n.js`
  turns that into an element and puts the words in with `textContent`.
- **Language.** Settings → Language is Follow system, English, or 简体中文.
  The page sets `<html lang>` to the catalog in use (`en` or `zh-CN`).
  Adding a language is described in `src/locales/README.md`.
- **The page never handles file paths.** "Send files…" and drag and drop
  are done by the app's Rust side; the page only asks for the picker. (A
  phone's picture is the one file the page reads itself: contents only.)
- **App icons are the phone's own.** They arrive in the `apps` event as the
  phone's system draws them, theme included. Show them as they are: no mask,
  no tint, no letters in their place.
- **Skeletons only while something is really on its way**, and never longer
  than `SKELETON_MS`.
- **Nothing moves while the window is idle.** The glass drifts when the page
  changes, pills and switches move when they're toggled. All of it stops
  with the desktop's reduced-motion setting.
- **One highlight per row.** In the bottom bar and the choices in Settings, the
  highlight is a copy of the row in the picked colours (`addGlide` in
  `main.js`), seen through a pill-shaped window that slides. Add a page or an
  option to the row itself and the copy follows.
- Keep the element ids that `main.js` looks up (or change both together).

## Talking to the app

`window.__TAURI__.core.invoke(name, args)` (wrapped as `invoke()` in
`main.js`) calls these commands:

| Command | Args | Does |
|---|---|---|
| `phone_state` | – | Current state as a list of events (below), on page load |
| `start_cast` | `{ app: null \| "com.package.name" }` | Show the phone screen, or one app |
| `pick_files_to_send` | `{ folders: bool }` | Open the file / folder picker and send what's picked |
| `cancel_transfer` | `{ id }` | Stop a transfer to the phone |
| `open_received_folder` | – | Open `~/Downloads/Olink` |
| `get_settings` / `set_settings` | `{ settings }` | `cast_quality` (`smooth`/`balanced`/`sharp`), `scroll_mode` (`swipe`/`scroll`), `desktop_notifications`, `share_clipboard`, `start_on_login` (booleans), `theme` (`system`/`midnight`/`classic`), `backdrop` (`glass`/`plain`), `language` (`system`/`en`/`zh-CN`), `pc_name` (text, ≤ 40 characters, no control characters; empty = the computer's name), `setup_done` (the first-start language welcome was answered; send it back unchanged). `get_settings` also returns `computer_name` (the name field's placeholder) and `effective_language` (`en` or `zh-CN`, after resolving `system`) |
| `answer_pairing` | `{ id, allow }` | Answer "Allow this phone to connect?" |
| `ui_log` | `{ msg }` | Write a line to the app's log |

Events arrive on the `"phone"` channel as `{ kind, ... }`:

| `kind` | Fields | Meaning |
|---|---|---|
| `qr` | `svg`, `addr` | Pairing QR code |
| `connected` / `disconnected` | `peer` | Phone connection |
| `battery` | `level`, `charging` | Phone battery |
| `casting` | `on` | Phone screen window open |
| `apps` | `apps: [{pkg, name, icon, recent}]` | Apps that can be shown alone; `icon` is a checked `data:image/…` URL or empty |
| `notification` | `app`, `title`, `text` | A phone notification |
| `transfer` | `id`, `outgoing`, `state`, `files`, `bytes`, `done` | File transfer; `state` is `waiting`, `sending`, `receiving`, `done` or `failed` |
| `pair_request` / `pair_request_done` | `id`, `name`, `model`, `addr` / `id`, `allowed` | Pairing question (answer within 20 s) |
| `error` | `msg` | Something to tell the user |
| `fatal` | `msg` | The phone connection can't run (shown as a banner) |

## Window and sizes

Default 960×640, minimum 720×480. The window only exists while it's open
(closing it ends its process; the app keeps running in the tray), so the
page always starts fresh and rebuilds itself from `phone_state`.
