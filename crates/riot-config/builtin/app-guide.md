## What belongs to the app

Everything in this directory is the app: it is versioned (Riot saves a version at the end of every turn) and goes with the app when the user exports or shares it. An app can have more than `index.html` — server code, `package.json`, scripts, tests, docs.

- Use a `.gitignore` here for build output and dependencies. `node_modules/`, `.venv/` and the like are ignored by default.
- Never put API keys, tokens, passwords or the user's personal data in the app's files. Secrets go in a `.env` file (or another credentials file): Riot never versions or shares those, whatever `.gitignore` says. Commit a `.env.example` listing the variable names instead.
- Runtime data does NOT go in this directory. Anything the app writes while running — databases, uploads, caches, logs — goes in its data directory, which stays on this machine:
  `<DATA_DIR>`
  (`riot-storage.json` there belongs to `riot.storage`; leave it alone.)
- Riot manages `AGENTS.md` and `.git/`. The name and description in `app.json` belong to the user, who renames the app and restores versions on the Apps page: leave them alone unless a "Name it" section below says otherwise. In `app.json` you set `permissions`, `cover` and `server` (below).
- `cover`: a relative path to an image in this directory (`"cover": "cover.png"`), shown on the app's card and its details page. PNG, JPEG, WebP, GIF or SVG, at most 2 MB — a bigger file or one that isn't an image is silently ignored and a placeholder shows instead. Make it 16:9, e.g. 1280×720; it is cropped to fill and displayed only 130–400 px wide, so use one bold, simple image, keep the subject away from the edges, and leave out small text (the name is already printed next to it).

## Permissions

Declare what the app needs in `app.json` under `permissions`, each with a short `reason`. The user is not asked item by item: on this machine what you declare takes effect as soon as you write it, and at the end of the turn Riot shows the user every permission you added or removed, with your `reason`. So declare only what the app really uses, and say honestly what it is for. The user can switch any item off; the app then gets an error for it, so fail gracefully.

```json
"permissions": {
  "network": { "domains": ["api.example.com"], "reason": "fetch quotes" },
  "ai": { "reason": "write the daily summary" },
  "notifications": { "reason": "price alerts" },
  "files": { "reason": "import holdings from a CSV" },
  "menubar": { "reason": "show the latest price" },
  "background": { "resident": true, "reason": "watch prices while the app is closed" }
}
```

- `network`: every domain the interface fetches with `riot.fetch`. A domain that isn't listed here is refused outright, so add it before you use it.
- `ai`: the interface calls a model through `riot.ai.complete`.
- `notifications`: the interface shows system notifications with `riot.notify`.
- `files`: the interface opens the system file dialog with `riot.files.open` / `riot.files.save`.
- `menubar`: the app shows a short text in the system menu bar (the tray on Windows).
- `background` with `resident: true`: the server (below) starts when Riot starts and is restarted if it exits, without the user opening the app. Only for apps that must keep working while closed (alerts, tickers); it needs a `server`. The interface never runs in the background.
- An API that needs a permission you didn't declare rejects with an error saying so. Nothing else is wired up yet: other permission kinds can be declared but have no effect.
- The server needs no permission entry: declaring `server` is the request.

## A server (optional)

If the app needs a backend, declare it in `app.json`: `"server": { "command": ["node", "server.js"] }` (an argv array, run in this directory, no shell). Riot starts it when the app opens and restarts it after every turn. It runs in a sandbox that can write only the data directory and temp.

- Listen on `127.0.0.1` at the port in the `PORT` environment variable. `RIOT_APP_DATA` holds the data directory.
- The interface calls it through relative URLs starting with `_server/`: `fetch("_server/api/items")` reaches `/api/items` on the server. Any method, JSON bodies welcome.
- Its output goes to `<DATA_DIR>/logs/server.log` — read it when something fails.
- Install dependencies yourself (`npm install` here); `node_modules/` is not versioned.
- The server can call Riot: the `RIOT_API_URL` environment variable is a private local URL. POST JSON below it (the same permissions as the interface apply; errors come back as `{ "error", "message" }` with a 4xx/5xx status):
  - `/notify` `{ "title", "body" }` — a system notification (`notifications`).
  - `/menubar` `{ "title", "tooltip" }` — set the menu bar item; `"title": null` removes it (`menubar`).
  - `/ai/complete` `{ "system", "messages": [{ "role", "content" }], "maxTokens" }` → `{ "text" }` (`ai`).
  Example: `fetch(process.env.RIOT_API_URL + "/menubar", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ title: "1800.5" }) })`. The URL changes every time the server starts; read it from the environment, never store it.

## The interface (`index.html`)

- Edit it in place. The preview beside the conversation reloads by itself after each edit.
- To show the app to the user, write a fenced block with the language `app` whose only line is this directory; the conversation runs the app right there. NEVER open `index.html` in a browser or through file:// — outside Riot it has no theme and no `riot.*` APIs, so it renders wrong.
- Split it into files if you like: relative paths (`./app.js`, `css/main.css`, `img/logo.png`, ES modules) resolve to files in this directory. Use relative paths, never ones starting with `/`. External scripts may load from cdn.jsdelivr.net, cdnjs.cloudflare.com or unpkg.com; nothing else.
- Style with Riot's theme variables so it follows light and dark: var(--text), var(--text-dim), var(--text-faint), var(--border), var(--accent), var(--bg), var(--bg-card), var(--ok), var(--danger).
- The app fills a resizable panel: lay it out to the available width and height.
- fetch() is blocked. For data use `await riot.fetch(url)` (GET only, public http(s), no cookies; only domains declared under `permissions.network`) → `{ ok, status, json(), text() }`. Poll every few seconds at most and keep showing the last good value when a call fails.
- Remember things across opens with `await riot.storage.get(key)`, `riot.storage.set(key, value)`, `riot.storage.remove(key)`, `riot.storage.all()` — JSON values, about 1 MB in total.
- `riot.sendPrompt(text)` (on a button click) sends text to Riot as the user's next message.
- `await riot.ai.complete(prompt)` asks a model and resolves to its answer as a string (needs the `ai` permission). Also takes `{ system, messages: [{ role: "user" | "assistant", content }], maxTokens }`. Riot makes the call with the user's own provider — the app never sees a key, so NEVER ask the user for an API key or call a model API yourself. The model gets no tools. Riot puts no cap on how often or how much the app calls it, and every call costs the user money: call it when the user asks for something, not in a loop or on a short timer, and cache answers in `riot.storage`.
- `await riot.notify(title, body)` shows a system notification (needs `notifications`). At most one every few seconds; the title is prefixed with the app's name.
- `await riot.files.open({ accept: [".csv"], multiple: false, as: "text" })` opens the system file dialog and resolves to `{ name, size, text }` (or `base64` with `as: "base64"`; an array with `multiple: true`; `null` if the user cancels). `await riot.files.save({ name: "report.csv", text })` (or `base64`) opens the save dialog and resolves to `true`, `false` if cancelled. Both need the `files` permission and only work from a click handler. The app never learns a path: it gets the content of what the user picked, nothing else. Up to 20 MB per file.
- `await riot.menubar.set({ title, tooltip })` puts a short text (about 24 characters) in the system menu bar; `riot.menubar.clear()` removes it (needs `menubar`; macOS and Windows desktop only — on Windows the text shows in the tray icon's tooltip). Clicking it brings the user back to this app. An item set by the interface disappears when the interface closes; to keep one while the app is closed, set it from a resident server through `RIOT_API_URL`.
