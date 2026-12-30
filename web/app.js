// The Nightherd web app: what the person's phone or other computer shows
// of the bots on their desktop. It has no data of its own. Everything it
// shows it asks the desktop's gateway for, with the token this device got
// when it was paired. The token goes in the Authorization header of every
// request and never in an address.
"use strict";

(() => {
  const KEY = "nightherd.device";
  const REVOKED = "This device was revoked or disconnected. Pair again from desktop.";
  const INLINE_IMAGES = ["image/png", "image/jpeg", "image/gif", "image/webp"];
  const MAX_UPLOAD_BYTES = 16 * 1024 * 1024;
  const root = document.getElementById("app");

  // State

  const state = {
    auth: loadAuth(),
    banner: "",
    tab: "chats",
    connected: false,
    bots: [],
    rooms: [],
    seen: {},
    last: {},
    conv: null,
    entries: [],
    more: false,
    live: {},
    approvals: [],
    choices: [],
    drafts: [],
    routines: [],
    memory: { scope: "shared", facts: [], text: "", filter: "", loading: false },
    pending: [],
    // By bot: its browser as the desktop last told it, and how large its page is on its picture.
    browsers: {},
    viewports: {},
    push: "unknown",
    error: "",
  };
  let stream = null;
  let shell = null;
  const blobs = new Map();

  function loadAuth() {
    try {
      const kept = JSON.parse(localStorage.getItem(KEY) || "null");
      return kept && typeof kept.token === "string" ? kept : null;
    } catch (_) {
      return null;
    }
  }

  function saveAuth(auth) {
    state.auth = auth;
    try {
      if (auth) localStorage.setItem(KEY, JSON.stringify(auth));
      else localStorage.removeItem(KEY);
    } catch (_) {
      // Private browsing: the device stays paired until the page is closed.
    }
  }

  // The DOM, in short

  function h(tag, props, ...children) {
    const el = document.createElement(tag);
    for (const [key, value] of Object.entries(props || {})) {
      if (value === null || value === undefined || value === false) continue;
      if (key === "class") el.className = value;
      else if (key === "text") el.textContent = value;
      else if (key.startsWith("on")) el.addEventListener(key.slice(2), value);
      else if (value === true) el.setAttribute(key, "");
      else el.setAttribute(key, String(value));
    }
    for (const child of children.flat(Infinity)) {
      if (child === null || child === undefined || child === false) continue;
      el.append(child.nodeType ? child : document.createTextNode(String(child)));
    }
    return el;
  }

  function fill(el, ...children) {
    el.replaceChildren(...children.flat(Infinity).filter((child) => child !== null && child !== undefined && child !== false));
    return el;
  }

  function button(label, onclick, kind) {
    return h("button", { type: "button", class: `btn ${kind || ""}`.trim(), onclick }, label);
  }

  // Runs what a button does once, and shows what went wrong.
  function acting(action) {
    return async (event) => {
      const el = event.currentTarget;
      if (el.disabled) return;
      el.disabled = true;
      try {
        await action();
      } catch (e) {
        toast(e.message || String(e));
      } finally {
        el.disabled = false;
      }
    };
  }

  let toastTimer = 0;
  function toast(text) {
    if (!shell) return;
    shell.toast.textContent = text;
    shell.toast.classList.add("shown");
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => shell.toast.classList.remove("shown"), 5000);
  }

  function when(at) {
    const date = at ? new Date(at) : null;
    if (!date || Number.isNaN(date.getTime())) return "";
    const today = new Date().toDateString() === date.toDateString();
    const options = today ? { hour: "2-digit", minute: "2-digit" } : { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" };
    return date.toLocaleString(undefined, options);
  }

  function size(bytes) {
    if (!(bytes >= 0)) return "";
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
    return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
  }

  function short(value, most) {
    const text = typeof value === "string" ? value : JSON.stringify(value, null, 2);
    if (!text) return "";
    return text.length > most ? `${text.slice(0, most)}…` : text;
  }

  // One paragraph's `code` and **strong** words. Everything else stays the
  // text it is: nothing a bot wrote is ever taken for markup.
  function inline(text) {
    const nodes = [];
    const marks = /`([^`\n]+)`|\*\*([^*\n]+)\*\*/g;
    let at = 0;
    for (let found = marks.exec(text); found; found = marks.exec(text)) {
      if (found.index > at) nodes.push(text.slice(at, found.index));
      nodes.push(found[1] !== undefined ? h("code", null, found[1]) : h("strong", null, found[2]));
      at = found.index + found[0].length;
    }
    if (at < text.length) nodes.push(text.slice(at));
    return nodes;
  }

  // Text as a bot writes it: paragraphs, and code between fences.
  function prose(text) {
    const parts = String(text || "").split("```");
    return parts.map((part, at) => {
      if (at % 2 === 1) return h("pre", { class: "code" }, part.replace(/^[\w+-]*\n/, "").replace(/\n$/, ""));
      return part.trim() ? h("div", { class: "prose" }, inline(part.replace(/^\n+|\n+$/g, ""))) : null;
    });
  }

  // The gateway

  class ApiError extends Error {
    constructor(message, code, status) {
      super(message);
      this.code = code;
      this.status = status;
    }
  }

  function revoked() {
    if (!state.auth) return;
    saveAuth(null);
    state.banner = REVOKED;
    stopStream();
    render();
  }

  async function request(path, options) {
    const headers = Object.assign({}, options.headers);
    if (state.auth) headers.Authorization = `Bearer ${state.auth.token}`;
    let response;
    try {
      response = await fetch(path, Object.assign({}, options, { headers, cache: "no-store", credentials: "omit" }));
    } catch (_) {
      throw new ApiError("Your desktop cannot be reached right now.", "offline", 0);
    }
    if (response.status === 401 && state.auth && path !== "/api/pair") {
      revoked();
      throw new ApiError(REVOKED, "unauthorized", 401);
    }
    return response;
  }

  async function api(op, params) {
    const response = await request(`/api/${op}`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(params || {}),
    });
    let body = null;
    try {
      body = await response.json();
    } catch (_) {
      body = null;
    }
    if (!response.ok || !body || body.ok === false) {
      const message = (body && body.error) || `The desktop answered ${response.status}.`;
      throw new ApiError(message, body && body.code, response.status);
    }
    return body;
  }

  // The bytes of an attachment, as an address of this page alone.
  async function blobUrl(id) {
    if (blobs.has(id)) return blobs.get(id);
    const loading = (async () => {
      const response = await request(`/blob/${encodeURIComponent(id)}`, { method: "GET" });
      if (!response.ok) throw new ApiError("The file is not there any more.", "not_found", response.status);
      return URL.createObjectURL(await response.blob());
    })();
    blobs.set(id, loading);
    loading.catch(() => blobs.delete(id));
    return loading;
  }

  // What happens, while it happens

  function stopStream() {
    if (stream) stream.abort();
    stream = null;
    state.connected = false;
  }

  async function follow() {
    stopStream();
    const mine = new AbortController();
    stream = mine;
    let cursor = "";
    let wait = 500;
    while (stream === mine && state.auth) {
      try {
        const response = await fetch(`/events?cursor=${encodeURIComponent(cursor)}`, {
          headers: { Authorization: `Bearer ${state.auth.token}`, Accept: "text/event-stream" },
          cache: "no-store",
          credentials: "omit",
          signal: mine.signal,
        });
        if (response.status === 401) return revoked();
        if (!response.ok || !response.body) throw new Error(`events: ${response.status}`);
        setConnected(true);
        wait = 500;
        const reader = response.body.getReader();
        const decoder = new TextDecoder();
        let text = "";
        for (;;) {
          const { value, done } = await reader.read();
          if (done) break;
          text += decoder.decode(value, { stream: true });
          let end;
          while ((end = text.indexOf("\n\n")) >= 0) {
            const frame = text.slice(0, end);
            text = text.slice(end + 2);
            const told = frameOf(frame);
            if (told.event === "revoked") return revoked();
            if (told.event === "events" && told.data) {
              const batch = JSON.parse(told.data);
              if (batch.cursor) cursor = batch.cursor;
              if (batch.reset) refresh();
              else (batch.events || []).forEach(happened);
            }
          }
        }
      } catch (_) {
        // Tried again below.
      }
      if (stream !== mine) return;
      setConnected(false);
      await new Promise((done) => setTimeout(done, wait));
      wait = Math.min(wait * 2, 8000);
    }
  }

  function frameOf(frame) {
    const told = { event: "message", data: "" };
    for (const line of frame.split("\n")) {
      if (line.startsWith("event:")) told.event = line.slice(6).trim();
      else if (line.startsWith("data:")) told.data += line.slice(5).trim();
    }
    return told;
  }

  function setConnected(connected) {
    if (state.connected === connected) return;
    state.connected = connected;
    // Back again: what was missed meanwhile.
    if (connected && shell) refresh();
    renderHeader();
  }

  let cardsTimer = 0;
  function cardsSoon() {
    clearTimeout(cardsTimer);
    cardsTimer = setTimeout(() => loadCards().catch(() => {}), 400);
  }

  function liveOf(conv) {
    if (!state.live[conv]) state.live[conv] = { status: null, turn: null, parts: {} };
    return state.live[conv];
  }

  function happened(event) {
    const conv = event.conv;
    const open = conv && conv === state.conv;
    switch (event.type) {
      case "entry": {
        const entry = event.entry;
        if (!entry) break;
        if (entry.author !== "user") state.last[conv] = Math.max(state.last[conv] || 0, entry.seq);
        if (entry.body && entry.body.part) delete liveOf(conv).parts[entry.body.part];
        if (["approval", "choice", "draft"].includes(entry.kind)) cardsSoon();
        if (open) {
          upsert(entry);
          renderMessages();
          readSoon();
        } else renderList();
        break;
      }
      case "update":
      case "edited":
      case "deleted":
      case "card_updated":
      case "reaction_added":
      case "reaction_removed": {
        const entry = open && state.entries.find((known) => known.id === event.id);
        if (entry) {
          entry.body = Object.assign({}, entry.body, event.body);
          renderMessages();
        }
        cardsSoon();
        break;
      }
      case "delta": {
        const live = liveOf(conv);
        live.parts[event.part] = (live.parts[event.part] || "") + (event.text || "");
        if (open) renderLive();
        break;
      }
      case "status":
        liveOf(conv).status = event.status;
        renderList();
        if (open) renderLive();
        break;
      case "turn_started":
        liveOf(conv).turn = event.turn;
        if (open) renderLive();
        break;
      case "turn_ended": {
        const live = liveOf(conv);
        live.turn = null;
        live.parts = {};
        if (open) renderLive();
        break;
      }
      case "seen":
        state.seen[conv] = Math.max(state.seen[conv] || 0, event.seq || 0);
        renderList();
        break;
      // A bot's browser went somewhere, was handed over, given back or closed. The card of a handover follows by its own update.
      case "browser":
        if (!event.bot) break;
        state.browsers[event.bot] = event.browser || null;
        if (!event.browser || !event.browser.handover) delete state.viewports[event.bot];
        if (open) {
          renderBrowser();
          // A card of a handover that the browser no longer has is closed.
          renderMessages();
        }
        break;
      default:
        break;
    }
  }

  function upsert(entry) {
    const at = state.entries.findIndex((known) => known.id === entry.id);
    if (at >= 0) state.entries[at] = entry;
    else state.entries.push(entry);
    state.entries.sort((a, b) => a.seq - b.seq);
  }

  // Loading

  async function refresh() {
    try {
      const [bots, rooms, marks, read] = await Promise.all([
        api("bot.list"),
        api("room.list"),
        api("timeline.seen"),
        api("remote.read_list"),
      ]);
      state.bots = bots.bots || [];
      state.rooms = rooms.rooms || [];
      state.seen = Object.assign({}, marks.seen);
      state.last = Object.assign({}, marks.last);
      for (const [conv, mark] of Object.entries(read.read || {})) {
        state.seen[conv] = Math.max(state.seen[conv] || 0, mark.cursor || 0);
      }
      state.error = "";
    } catch (e) {
      if (e.code === "unauthorized") return;
      state.error = e.message;
    }
    renderList();
    renderMemoryScopes();
    loadCards().catch(() => {});
    if (state.conv) loadConv(state.conv, true).catch(() => {});
    if (state.tab === "routines") loadRoutines().catch(() => {});
  }

  async function loadCards() {
    const [approvals, choices, drafts] = await Promise.all([api("approval.list"), api("choice.list"), api("draft.list")]);
    state.approvals = approvals.approvals || [];
    state.choices = choices.choices || [];
    state.drafts = drafts.drafts || [];
    renderNav();
    if (state.tab === "inbox") renderInbox();
  }

  async function loadRoutines() {
    state.routines = (await api("routine.list")).routines || [];
    if (state.tab === "routines") renderRoutines();
  }

  async function loadMemory() {
    const memory = state.memory;
    memory.loading = true;
    renderMemory();
    try {
      if (memory.scope === "shared") {
        const listed = await api("know.list", { scope: "shared", limit: 200 });
        Object.assign(memory, { facts: listed.facts || [], text: "" });
      } else {
        const shown = await api("memory.show", { bot: memory.scope });
        Object.assign(memory, { facts: shown.facts || [], text: shown.text || "" });
      }
    } catch (e) {
      Object.assign(memory, { facts: [], text: "" });
      toast(e.message);
    }
    memory.loading = false;
    renderMemory();
  }

  async function loadConv(conv, quiet) {
    const listed = await api("timeline.list", { conv, limit: 200 });
    if (state.conv !== conv) return;
    state.entries = listed.entries || [];
    state.more = Boolean(listed.more);
    const live = liveOf(conv);
    const told = listed.live || {};
    live.status = told.status ? told.status.status : null;
    live.turn = told.turn || null;
    live.parts = {};
    for (const part of told.parts || []) live.parts[part.part] = part.text || "";
    renderMessages(!quiet);
    renderLive();
    readSoon();
    if (conv.startsWith("bot:")) loadBrowser(conv.slice(4));
  }

  async function loadOlder() {
    const first = state.entries[0];
    if (!first) return;
    const conv = state.conv;
    const listed = await api("timeline.list", { conv, limit: 200, before: first.seq });
    if (state.conv !== conv) return;
    state.entries = (listed.entries || []).concat(state.entries);
    state.more = Boolean(listed.more);
    renderMessages();
  }

  let readTimer = 0;
  function readSoon() {
    clearTimeout(readTimer);
    readTimer = setTimeout(() => {
      const conv = state.conv;
      const last = state.entries[state.entries.length - 1];
      if (!conv || !last || document.hidden || (state.seen[conv] || 0) >= last.seq) return;
      state.seen[conv] = last.seq;
      renderList();
      api("remote.read_set", { conv, cursor: last.seq }).catch(() => {});
    }, 300);
  }

  // Pairing

  function pairingScreen() {
    const query = new URLSearchParams(location.search);
    const narrow = window.matchMedia("(max-width: 760px)").matches;
    const code = h("input", {
      id: "pair-code",
      name: "code",
      class: "field code-field",
      autocomplete: "one-time-code",
      autocapitalize: "characters",
      spellcheck: "false",
      placeholder: "ABCD-EFGH",
      required: true,
      value: query.get("pair") || "",
    });
    const name = h("input", { id: "pair-name", name: "name", class: "field", maxlength: 64, value: narrow ? "Phone" : "Browser", required: true });
    const error = h("p", { class: "form-error", role: "alert" });
    const submit = h("button", { type: "submit", class: "btn primary wide" }, "Pair this device");
    const form = h(
      "form",
      {
        class: "pair-form",
        onsubmit: async (event) => {
          event.preventDefault();
          error.textContent = "";
          submit.disabled = true;
          try {
            const paired = await api("pair", { code: code.value.trim().toUpperCase(), name: name.value.trim() });
            saveAuth({ token: paired.token, device_id: paired.device_id, name: paired.name });
            state.banner = "";
            // The code is used up: it does not stay in the address or the history.
            history.replaceState(null, "", location.pathname);
            render();
          } catch (e) {
            error.textContent =
              e.code === "invalid_code"
                ? "That code is not valid any more. Codes work once and for ten minutes. Make a new one on desktop."
                : e.message;
            submit.disabled = false;
          }
        },
      },
      h("label", { for: "pair-code" }, "Pairing code"),
      code,
      h("label", { for: "pair-name" }, "Device name"),
      name,
      error,
      submit,
    );
    return h(
      "main",
      { class: "pair" },
      h(
        "section",
        { class: "pair-card" },
        h("img", { class: "pair-logo", src: "/icon.svg", alt: "", width: 56, height: 56 }),
        h("h1", null, "Nightherd"),
        h("p", { class: "muted" }, "Connect this device to the bots on your desktop."),
        state.banner ? h("p", { class: "banner", role: "alert" }, state.banner) : null,
        form,
        h(
          "p",
          { class: "hint" },
          "On desktop, open Settings → Connected Devices and choose Pair a device, or run ",
          h("code", null, "nightherd-botd remote pair"),
          ". The code works once.",
        ),
      ),
    );
  }

  // The shell

  const TABS = [
    ["chats", "Chats"],
    ["inbox", "Approvals"],
    ["routines", "Routines"],
    ["memory", "Memory"],
  ];

  function buildShell() {
    const el = {
      header: h("header", { class: "top" }),
      nav: h("nav", { class: "nav", "aria-label": "Sections" }),
      list: h("div", { class: "list" }),
      conv: h("section", { class: "conv" }),
      inbox: h("section", { class: "page", "data-tab": "inbox" }),
      routines: h("section", { class: "page", "data-tab": "routines" }),
      memory: h("section", { class: "page", "data-tab": "memory" }),
      toast: h("div", { class: "toast", role: "status" }),
    };
    el.chats = h("section", { class: "chats", "data-tab": "chats" }, h("aside", { class: "list-pane" }, el.list), el.conv);
    el.root = h("div", { class: "shell" }, el.header, el.nav, h("main", { class: "main" }, el.chats, el.inbox, el.routines, el.memory), el.toast);
    return el;
  }

  function render() {
    if (!state.auth) {
      shell = null;
      root.className = "";
      fill(root, pairingScreen());
      return;
    }
    if (!shell) {
      shell = buildShell();
      root.className = "";
      fill(root, shell.root);
      buildMemory();
      renderConv();
      refresh();
      follow();
      pushState();
    }
    renderHeader();
    renderNav();
    showTab();
  }

  function showTab() {
    shell.root.dataset.tab = state.tab;
    shell.root.dataset.view = state.conv ? "conv" : "list";
    if (state.tab === "inbox") renderInbox();
    if (state.tab === "routines") renderRoutines();
    if (state.tab === "memory") renderMemory();
  }

  function go(tab) {
    state.tab = tab;
    renderNav();
    showTab();
    if (tab === "inbox") loadCards().catch((e) => toast(e.message));
    if (tab === "routines") loadRoutines().catch((e) => toast(e.message));
    if (tab === "memory") loadMemory();
  }

  function renderHeader() {
    if (!shell) return;
    const pushLabels = {
      on: "Notifications on",
      off: "Turn on notifications",
      blocked: "Notifications blocked",
      insecure: "Notifications need HTTPS",
      unsupported: "Notifications unavailable",
      unknown: "Notifications…",
    };
    const push = state.push === "off" ? button(pushLabels.off, acting(pushOn), "ghost small") : h("span", { class: `pill quiet push-${state.push}` }, pushLabels[state.push]);
    fill(
      shell.header,
      h("div", { class: "brand" }, h("img", { src: "/icon.svg", alt: "", width: 28, height: 28 }), h("strong", null, "Nightherd")),
      h("span", { class: `pill ${state.connected ? "ok" : "warn"}`, role: "status" }, h("i", { class: "dot" }), state.connected ? "Connected" : "Reconnecting"),
      h("span", { class: "spacer" }),
      h("span", { class: "device", title: "This device" }, state.auth.name || "This device"),
      push,
      button("Sign out", signOut, "ghost small"),
      h("p", { class: "desk-note" }, "Secrets and permissions are managed on desktop."),
    );
  }

  function renderNav() {
    if (!shell) return;
    const waiting = state.approvals.length + state.choices.length + state.drafts.length;
    fill(
      shell.nav,
      TABS.map(([tab, label]) =>
        h(
          "button",
          { type: "button", class: `nav-item ${state.tab === tab ? "current" : ""}`, "aria-current": state.tab === tab ? "page" : null, onclick: () => go(tab) },
          h("span", { class: `nav-icon icon-${tab}`, "aria-hidden": "true" }),
          h("span", { class: "nav-label" }, label),
          tab === "inbox" && waiting ? h("span", { class: "badge" }, String(waiting)) : null,
        ),
      ),
    );
  }

  async function signOut() {
    if (!window.confirm("Sign out on this device? To shut it out for good, revoke it under Connected Devices on desktop.")) return;
    try {
      const registration = "serviceWorker" in navigator ? await navigator.serviceWorker.getRegistration() : null;
      const subscription = registration && registration.pushManager ? await registration.pushManager.getSubscription() : null;
      if (subscription) {
        await api("push.unsubscribe", { endpoint: subscription.endpoint }).catch(() => {});
        await subscription.unsubscribe().catch(() => {});
      }
    } catch (_) {
      // Signing out does not wait for the push service.
    }
    saveAuth(null);
    state.banner = "";
    state.conv = null;
    stopStream();
    render();
  }

  // Chats

  function statusOf(bot) {
    const live = state.live[`bot:${bot.id}`];
    const told = (live && live.status) || (bot.session && bot.session.status !== "none" && bot.session.status) || (bot.terminal && bot.terminal.status) || "none";
    if (told === "working") return ["working", "Working"];
    if (told === "waiting" || told === "blocked") return ["waiting", "Waiting for you"];
    if (told === "error") return ["error", "Error"];
    if (told === "idle" || told === "done") return ["idle", "Idle"];
    return ["off", "Not running"];
  }

  function unread(conv) {
    return (state.last[conv] || 0) > (state.seen[conv] || 0);
  }

  function renderList() {
    if (!shell) return;
    const row = (conv, title, sub, dot, preview) =>
      h(
        "button",
        { type: "button", class: `row ${state.conv === conv ? "current" : ""}`, onclick: () => openConv(conv) },
        dot,
        h("span", { class: "row-text" }, h("span", { class: "row-title" }, title), h("span", { class: "row-sub" }, sub), preview ? h("span", { class: "row-preview" }, preview) : null),
        unread(conv) ? h("span", { class: "badge", "aria-label": "Unread" }, "new") : null,
      );
    const bots = state.bots.map((bot) => {
      const [kind, label] = statusOf(bot);
      const last = bot.last && bot.last.text ? short(bot.last.text.replace(/\s+/g, " "), 80) : "";
      return row(`bot:${bot.id}`, bot.name || bot.id, `${bot.harness || "bot"} · ${label}`, h("i", { class: `dot status-${kind}`, title: label }), last);
    });
    const rooms = state.rooms.map((room) => {
      const last = room.last && room.last.text ? short(room.last.text.replace(/\s+/g, " "), 80) : "";
      return row(`room:${room.id}`, room.name || room.id, `${(room.members || []).length} members`, h("i", { class: "dot room-dot" }), last);
    });
    fill(
      shell.list,
      state.error ? h("p", { class: "banner" }, state.error) : null,
      h("h2", { class: "list-head" }, "Bots"),
      bots.length ? bots : h("p", { class: "empty" }, "No bots yet. Create one on desktop."),
      rooms.length ? [h("h2", { class: "list-head" }, "Rooms"), rooms] : null,
    );
    renderConvHead();
  }

  function convName(conv) {
    const [kind, id] = [conv.slice(0, conv.indexOf(":")), conv.slice(conv.indexOf(":") + 1)];
    if (kind === "bot") {
      const bot = state.bots.find((known) => known.id === id);
      return bot ? bot.name || id : id;
    }
    const room = state.rooms.find((known) => known.id === id);
    return room ? room.name || id : id;
  }

  function openConv(conv) {
    if (state.conv === conv) {
      shell.root.dataset.view = "conv";
      return;
    }
    state.conv = conv;
    state.entries = [];
    state.pending = [];
    state.tab = "chats";
    renderNav();
    renderConv();
    renderList();
    showTab();
    loadConv(conv).catch((e) => toast(e.message));
  }

  function closeConv() {
    state.conv = null;
    renderConv();
    renderList();
    showTab();
  }

  // The parts of an open conversation that stay while it is open, so that
  // what is being written is never drawn anew.
  let convEl = null;

  function renderConv() {
    if (!shell) return;
    if (!state.conv) {
      convEl = null;
      fill(shell.conv, h("div", { class: "conv-empty" }, h("img", { src: "/icon.svg", alt: "", width: 64, height: 64 }), h("p", null, "Choose a bot to read and write.")));
      return;
    }
    const conv = state.conv;
    const text = h("textarea", { class: "composer-text", rows: 1, placeholder: "Message", "aria-label": "Message", enterkeyhint: "send" });
    const file = h("input", { type: "file", multiple: true, class: "hidden", onchange: () => attach(file) });
    const send = h("button", { type: "submit", class: "btn primary" }, "Send");
    convEl = {
      head: h("div", { class: "conv-head" }),
      browser: h("div", { class: "browser-bar" }),
      messages: h("div", { class: "messages", role: "log" }),
      live: h("div", { class: "live" }),
      pending: h("div", { class: "pending" }),
      text,
      send,
    };
    text.addEventListener("input", () => {
      text.style.height = "auto";
      text.style.height = `${Math.min(text.scrollHeight, 160)}px`;
    });
    text.addEventListener("keydown", (event) => {
      const desktop = window.matchMedia("(min-width: 761px)").matches;
      if (event.key === "Enter" && !event.shiftKey && !event.isComposing && desktop) {
        event.preventDefault();
        form.requestSubmit();
      }
    });
    const form = h(
      "form",
      {
        class: "composer",
        onsubmit: (event) => {
          event.preventDefault();
          sendMessage(conv);
        },
      },
      convEl.pending,
      h(
        "div",
        { class: "composer-row" },
        h("button", { type: "button", class: "btn ghost icon-btn", title: "Attach a file", "aria-label": "Attach a file", onclick: () => file.click() }, h("span", { class: "nav-icon icon-attach", "aria-hidden": "true" })),
        file,
        text,
        send,
      ),
    );
    fill(shell.conv, convEl.head, convEl.browser, convEl.messages, convEl.live, form);
    renderConvHead();
    renderBrowser();
    renderMessages(true);
    renderPending();
  }

  function renderConvHead() {
    if (!convEl || !state.conv) return;
    const conv = state.conv;
    const bot = conv.startsWith("bot:") ? state.bots.find((known) => known.id === conv.slice(4)) : null;
    const [kind, label] = bot ? statusOf(bot) : ["room", "Room"];
    fill(
      convEl.head,
      h("button", { type: "button", class: "btn ghost back", "aria-label": "Back to chats", onclick: closeConv }, "‹"),
      h("i", { class: `dot ${bot ? `status-${kind}` : "room-dot"}` }),
      h("div", { class: "conv-title" }, h("strong", null, convName(conv)), h("span", { class: "muted" }, bot ? `${bot.harness || "bot"} · ${label}` : label)),
      bot
        ? button(
            "Stop",
            acting(async () => {
              const stopped = await api("bot.stop", { bot: bot.id });
              toast(stopped.stopped ? `Stopped ${bot.name || bot.id}.` : `${bot.name || bot.id} had nothing to stop.`);
            }),
            "danger small",
          )
        : null,
    );
  }

  function renderPending() {
    if (!convEl) return;
    fill(
      convEl.pending,
      state.pending.map((one) =>
        h(
          "span",
          { class: `chip ${one.error ? "failed" : ""}` },
          one.id ? one.name : one.error ? `${one.name}: ${one.error}` : `${one.name} · uploading…`,
          h(
            "button",
            {
              type: "button",
              class: "chip-x",
              "aria-label": `Remove ${one.name}`,
              onclick: () => {
                state.pending = state.pending.filter((kept) => kept !== one);
                renderPending();
              },
            },
            "×",
          ),
        ),
      ),
    );
  }

  async function attach(input) {
    const files = Array.from(input.files || []);
    input.value = "";
    for (const file of files) {
      const one = { name: file.name || "file", id: null, error: "" };
      state.pending.push(one);
      renderPending();
      try {
        if (file.size > MAX_UPLOAD_BYTES) throw new ApiError(`larger than ${size(MAX_UPLOAD_BYTES)}`, "too_large", 413);
        const response = await request(`/api/blob.put?name=${encodeURIComponent(one.name)}`, {
          method: "POST",
          headers: { "Content-Type": "application/octet-stream" },
          body: file,
        });
        const body = await response.json().catch(() => null);
        if (!response.ok || !body || !body.attachment) throw new ApiError((body && body.error) || "could not be uploaded", body && body.code, response.status);
        one.id = body.attachment.id;
      } catch (e) {
        one.error = e.message;
      }
      renderPending();
    }
  }

  async function sendMessage(conv) {
    if (!convEl) return;
    const text = convEl.text.value.trim();
    const ready = state.pending.filter((one) => one.id);
    if (state.pending.some((one) => !one.id && !one.error)) return toast("Wait for the upload to finish.");
    if (!text && !ready.length) return;
    const params = { text, client_id: `web-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}` };
    if (ready.length) params.attachments = ready.map((one) => one.id);
    convEl.send.disabled = true;
    try {
      if (conv.startsWith("bot:")) await api("message.send", Object.assign({ bot: conv.slice(4) }, params));
      else await api("room.send", Object.assign({ room: conv.slice(5) }, params));
      if (state.conv === conv) {
        convEl.text.value = "";
        convEl.text.style.height = "auto";
        state.pending = [];
        renderPending();
      }
    } catch (e) {
      toast(e.code === "secret_found" ? "This looks like it has a secret in it. Add secrets on desktop instead." : e.message);
    } finally {
      if (convEl) convEl.send.disabled = false;
    }
  }

  function renderLive() {
    if (!convEl || !state.conv) return;
    const live = liveOf(state.conv);
    const parts = Object.values(live.parts).filter(Boolean);
    const working = live.turn || live.status === "working" || parts.length;
    const near = nearBottom();
    fill(
      convEl.live,
      working ? h("div", { class: "msg them" }, h("div", { class: "bubble typing" }, parts.length ? prose(parts.join("\n\n")) : null, h("span", { class: "dots", "aria-label": "Working" }, h("i"), h("i"), h("i")))) : null,
    );
    renderConvHead();
    if (near) toBottom();
  }

  function nearBottom() {
    const el = convEl && convEl.messages;
    return !el || el.scrollHeight - el.scrollTop - el.clientHeight < 120;
  }

  function toBottom() {
    if (convEl) convEl.messages.scrollTop = convEl.messages.scrollHeight;
  }

  function renderMessages(jump) {
    if (!convEl) return;
    const near = jump || nearBottom();
    const shown = state.entries.map(entryView).filter(Boolean);
    fill(
      convEl.messages,
      state.more ? h("div", { class: "older" }, button("Show earlier messages", acting(loadOlder), "ghost small")) : null,
      shown.length ? shown : h("p", { class: "empty" }, "Nothing here yet. Say hello."),
    );
    if (near) toBottom();
  }

  function authorName(author) {
    if (author === "user") return "You";
    const [kind, id] = [author.slice(0, author.indexOf(":")), author.slice(author.indexOf(":") + 1)];
    if (kind === "bot") {
      const bot = state.bots.find((known) => known.id === id);
      return bot ? bot.name || id : id;
    }
    if (kind === "channel") return `${id} (outside)`;
    if (kind === "task") return "Background job";
    if (kind === "routine") return "Routine";
    return "Nightherd";
  }

  function attachmentsView(list) {
    if (!Array.isArray(list) || !list.length) return null;
    return h(
      "div",
      { class: "files" },
      list.map((one) => {
        if (!one || !one.id) return null;
        if (INLINE_IMAGES.includes(one.mime)) {
          const img = h("img", { class: "shot", alt: one.name || "image", loading: "lazy" });
          if (one.width && one.height) img.style.aspectRatio = `${one.width} / ${one.height}`;
          // Once it has its height, a chat that was at its end stays there.
          const pinned = nearBottom();
          img.addEventListener("load", () => pinned && toBottom());
          blobUrl(one.id)
            .then((url) => {
              img.src = url;
            })
            .catch(() => {
              img.alt = `${one.name || "image"} (not available)`;
              img.classList.add("missing");
            });
          return img;
        }
        return h(
          "button",
          {
            type: "button",
            class: "file",
            onclick: acting(async () => {
              const url = await blobUrl(one.id);
              const link = h("a", { href: url, download: one.name || "file" });
              document.body.append(link);
              link.click();
              link.remove();
            }),
          },
          h("span", { class: "nav-icon icon-attach", "aria-hidden": "true" }),
          h("span", { class: "file-name" }, one.name || "file"),
          h("span", { class: "muted" }, size(one.bytes)),
        );
      }),
    );
  }

  function card(kind, title, ...children) {
    return h("article", { class: `card card-${kind}` }, h("header", { class: "card-head" }, h("span", { class: "card-kind" }, kind), title ? h("strong", null, title) : null), children);
  }

  function stateBadge(text, tone) {
    return h("span", { class: `tag ${tone || ""}`.trim() }, String(text || "").replace(/_/g, " "));
  }

  const TONES = { pending: "warn", open: "warn", proposed: "warn", allowed: "ok", sent: "ok", answered: "ok", active: "ok", done: "ok", denied: "bad", failed: "bad", unsure: "bad", expired: "", paused: "", discarded: "", skipped: "", closed: "", completed: "", deleted: "" };

  function approvalCard(approval) {
    const review = approval.review;
    const pending = !approval.state || approval.state === "pending";
    const answerable = pending && approval.keys !== false;
    const decide = (allow) =>
      acting(async () => {
        await api("approval.decide", { id: approval.id, allow });
        approval.state = allow ? "allowed" : "denied";
        cardsSoon();
        renderMessages();
      });
    const args = approval.args === null || approval.args === undefined ? "" : short(approval.args, 1200);
    return card(
      "approval",
      approval.title || approval.tool || "Approval",
      approval.bot ? h("p", { class: "muted" }, `${authorName(`bot:${approval.bot}`)} asks to use ${approval.tool || "a tool"}${approval.subagent ? ` (in a background job)` : ""}`) : null,
      approval.reason ? h("p", null, approval.reason) : null,
      args ? h("pre", { class: "code" }, args) : null,
      review && review.reason ? h("p", { class: "review" }, h("span", { class: "tag warn" }, `review: ${review.by || "safety"}`), " ", review.reason) : null,
      approval.connector ? h("p", { class: "muted" }, `Connected app: ${approval.connector.plugin} · ${approval.connector.grade || ""}`) : null,
      answerable
        ? h("div", { class: "actions" }, button("Allow", decide(true), "primary"), button("Deny", decide(false), "danger"))
        : pending
          ? h("p", { class: "muted" }, "This one can only be answered in the bot's terminal on desktop.")
          : h("div", { class: "actions" }, stateBadge(approval.state, TONES[approval.state])),
    );
  }

  function choiceCard(choice) {
    const open = !choice.state || choice.state === "open";
    const options = (choice.options || []).map((option) => (typeof option === "string" ? { label: option } : option));
    const picked = new Set(choice.picked || []);
    const answer = (list) =>
      acting(async () => {
        await api("choice.answer", { id: choice.id, picked: list });
        Object.assign(choice, { state: "answered", picked: list });
        cardsSoon();
        renderMessages();
      });
    const several = Boolean(choice.several);
    const chosen = new Set();
    const optionButtons = options.map((option, at) => {
      const el = h(
        "button",
        {
          type: "button",
          class: `option ${picked.has(at) ? "picked" : ""}`,
          disabled: !open,
          onclick: (event) => {
            if (!several) return answer([at])(event);
            if (chosen.has(at)) chosen.delete(at);
            else chosen.add(at);
            el.classList.toggle("picked", chosen.has(at));
          },
        },
        h("span", { class: "option-label" }, option.label),
        option.description ? h("span", { class: "muted" }, option.description) : null,
      );
      return el;
    });
    return card(
      "question",
      choice.bot ? authorName(`bot:${choice.bot}`) : choice.asker ? choice.asker.name : "",
      h("p", { class: "question" }, choice.question),
      h("div", { class: "options" }, optionButtons),
      open
        ? h(
            "div",
            { class: "actions" },
            several
              ? button(
                  "Answer",
                  (event) => (chosen.size ? answer(Array.from(chosen).sort((a, b) => a - b))(event) : toast("Pick at least one.")),
                  "primary",
                )
              : null,
            button(
              "Skip",
              acting(async () => {
                await api("choice.skip", { id: choice.id });
                choice.state = "skipped";
                cardsSoon();
                renderMessages();
              }),
              "ghost",
            ),
          )
        : h("div", { class: "actions" }, stateBadge(choice.state, TONES[choice.state]), choice.answer ? h("span", { class: "muted" }, short(choice.answer, 200)) : null),
    );
  }

  function draftCard(draft) {
    const waits = ["pending", "failed"].includes(draft.state);
    const act = (op, next) =>
      acting(async () => {
        const done = await api(op, { id: draft.id });
        draft.state = (done.draft && done.draft.state) || next;
        cardsSoon();
        renderMessages();
        if (state.tab === "inbox") renderInbox();
      });
    return card(
      "draft",
      draft.title || draft.kind || "Draft",
      h("dl", { class: "facts" }, h("dt", null, "To"), h("dd", null, draft.target || "—"), draft.title ? [h("dt", null, "Subject"), h("dd", null, draft.title)] : null, draft.kind ? [h("dt", null, "Kind"), h("dd", null, draft.kind)] : null),
      h("div", { class: "draft-body" }, prose(draft.body)),
      draft.warning ? h("p", { class: "review" }, h("span", { class: "tag warn" }, "check"), " ", draft.warning) : null,
      waits ? h("div", { class: "actions" }, button("Send", act("draft.send", "sent"), "primary"), button("Discard", act("draft.discard", "discarded"), "danger")) : h("div", { class: "actions" }, stateBadge(draft.state, TONES[draft.state])),
    );
  }

  function routineActions(routine, actions) {
    const act = (op, done) =>
      acting(async () => {
        await api(op, { id: routine.id });
        toast(done);
        loadRoutines().catch(() => {});
      });
    const all = {
      approve: () => button("Approve", act("routine.approve", "Routine approved."), "primary"),
      pause: () => button("Pause", act("routine.pause", "Routine paused."), ""),
      resume: () => button("Resume", act("routine.resume", "Routine resumed."), "primary"),
      run: () => button("Run now", act("routine.run", "Routine started."), ""),
      delete: () =>
        button(
          "Delete",
          (event) => {
            if (window.confirm(`Delete the routine "${routine.name || routine.id}"?`)) act("routine.delete", "Routine deleted.")(event);
          },
          "danger",
        ),
    };
    return h("div", { class: "actions" }, actions.filter((name) => all[name]).map((name) => all[name]()));
  }

  function routineCard(routine, actions) {
    const run = routine.last_run;
    const outcome = run ? `${run.state}${run.error ? `: ${run.error}` : run.answer ? `: ${short(run.answer.replace(/\s+/g, " "), 160)}` : ""}` : "";
    return card(
      "routine",
      routine.name || routine.id,
      h(
        "dl",
        { class: "facts" },
        h("dt", null, "Bot"),
        h("dd", null, authorName(`bot:${routine.bot}`)),
        h("dt", null, routine.trigger ? "Trigger" : "Schedule"),
        h("dd", null, h("code", null, routine.when || ""), routine.time_zone ? ` ${routine.time_zone}` : ""),
        routine.next_at ? [h("dt", null, "Next"), h("dd", null, when(routine.next_at))] : null,
        run ? [h("dt", null, "Last run"), h("dd", null, `${when(run.updated_at || run.created_at)} · ${outcome}`)] : null,
      ),
      routine.warning ? h("p", { class: "review" }, h("span", { class: "tag warn" }, "note"), " ", routine.warning) : null,
      h("div", { class: "card-foot" }, stateBadge(routine.state, TONES[routine.state]), routineActions(routine, actions)),
    );
  }

  function richCard(body) {
    const rich = body.card || {};
    switch (rich.kind) {
      case "link":
        return card("link", rich.title, rich.summary ? h("p", null, rich.summary) : null, h("p", { class: "muted url" }, rich.url));
      case "items":
        return card("list", rich.title, h("ul", { class: "items" }, (rich.items || []).map((item) => h("li", { class: `item-${item.status || "none"}` }, item.text))));
      case "progress":
        return card("progress", rich.label, h("progress", { max: 100, value: Number(rich.progress) || 0 }), h("span", { class: "muted" }, `${Number(rich.progress) || 0}%`));
      case "handoff":
        return card("handoff", `To ${rich.to || ""}`, h("p", null, rich.what));
      case "table":
        return card(
          "table",
          rich.title,
          h(
            "div",
            { class: "table-wrap" },
            h("table", null, h("thead", null, h("tr", null, (rich.columns || []).map((column) => h("th", null, column)))), h("tbody", null, (rich.rows || []).map((cells) => h("tr", null, cells.map((cell) => h("td", null, String(cell))))))),
          ),
        );
      default:
        return null;
    }
  }

  // A bot's browser: how it is, and the page it handed over to the person

  const BROWSER_WORDS = { waiting: ["Waiting for you", "warn"], active: ["Active", "ok"], closed: ["Closed", ""] };
  const HANDOVER_WORDS = { waiting: ["Waiting for you", "warn"], done: ["Done", "ok"], closed: ["Closed", ""] };
  // By handover: the field the person types into and the picture of the page. They stay while the chat is drawn anew,
  // so that what is being typed is never lost, and the picture does not flicker.
  const handovers = new Map();
  // The bots whose browser something is being done to: one thing at a time.
  const browsing = new Set();

  async function inBrowser(bot, work) {
    if (browsing.has(bot)) return;
    browsing.add(bot);
    try {
      await work();
    } catch (e) {
      toast(e.message || String(e));
    } finally {
      browsing.delete(bot);
    }
  }

  async function loadBrowser(bot) {
    try {
      state.browsers[bot] = (await api("browser.status", { bot })).browser || null;
    } catch (_) {
      // A desktop from before bots had browsers.
      return;
    }
    if (state.conv === `bot:${bot}`) {
      renderBrowser();
      // A card of a handover that the browser no longer has is closed.
      renderMessages();
    }
  }

  // The card of a handover as the desktop has it now, into the chat that shows it.
  function handoverNow(handover) {
    if (!handover || !handover.handover_id) return;
    for (const entry of state.entries) {
      const known = entry.body && entry.body.browser_handover;
      if (known && known.handover_id === handover.handover_id) entry.body = Object.assign({}, entry.body, { browser_handover: handover });
    }
    renderMessages();
  }

  // One thing the person does in a browser that is theirs for now. The answer is the page as it is afterwards.
  async function handoverAct(bot, action) {
    const view = await api("browser.handover_action", { bot, action });
    if (Array.isArray(view.viewport) && view.viewport[0] > 0 && view.viewport[1] > 0) state.viewports[bot] = view.viewport;
    handoverNow(view.handover);
    return view;
  }

  // Where on the page a tap on its picture is, in the page's own pixels.
  function pagePoint(event, img, viewport) {
    const box = img.getBoundingClientRect();
    if (!viewport || !(box.width > 0 && box.height > 0)) return null;
    const fx = (event.clientX - box.left) / box.width;
    const fy = (event.clientY - box.top) / box.height;
    if (!(fx >= 0 && fx <= 1 && fy >= 0 && fy <= 1)) return null;
    const within = (value, most) => Math.min(most - 1, Math.max(0, Math.round(value)));
    return { x: within(fx * viewport[0], viewport[0]), y: within(fy * viewport[1], viewport[1]) };
  }

  function handoverParts(handover) {
    const bot = handover.bot;
    let parts = handovers.get(handover.handover_id);
    if (!parts) {
      const input = h("input", { type: "password", class: "field handover-text", placeholder: "Type into the page", "aria-label": "Type into the page", autocomplete: "off", autocapitalize: "off", autocorrect: "off", spellcheck: "false", enterkeyhint: "send" });
      const img = h("img", { class: "shot handover-shot", alt: "The page in the bot's browser. Tap where you would tap on it." });
      parts = { input, img, shot: null, masked: true };
      handovers.set(handover.handover_id, parts);
      // A tap on the picture is a click on the page there. How large the page is the desktop says with every picture.
      img.addEventListener("click", (event) =>
        inBrowser(bot, async () => {
          if (!state.viewports[bot]) await handoverAct(bot, { kind: "refresh" });
          const at = pagePoint(event, img, state.viewports[bot]);
          if (!at) throw new Error("The page's picture is not ready yet. Refresh and try again.");
          await handoverAct(bot, { kind: "click", x: at.x, y: at.y });
        }),
      );
      input.addEventListener("keydown", (event) => {
        if (event.key !== "Enter" || event.isComposing) return;
        event.preventDefault();
        parts.enter();
      });
      // What was typed goes to the page and is gone from here, also when it could not be typed.
      parts.type = (submit) =>
        inBrowser(bot, async () => {
          const text = input.value;
          if (!text && !submit) return;
          input.value = "";
          await handoverAct(bot, text ? { kind: "type", text, submit: Boolean(submit) } : { kind: "key", key: "Enter" });
        });
      parts.enter = () => parts.type(true);
    }
    return parts;
  }

  // Whether a card that says it waits has nothing left to finish: the desktop said how the bot's browser is, and it is not
  // in that handover (it was closed, it ended, or the desktop's bots started anew).
  function handoverGone(handover) {
    const known = state.browsers[handover.bot];
    return Boolean(known) && !(known.running && known.handover && known.handover.handover_id === handover.handover_id);
  }

  function handoverCard(handover) {
    const bot = handover.bot;
    const kept = HANDOVER_WORDS[handover.state] ? handover.state : "waiting";
    const state_ = kept === "waiting" && handoverGone(handover) ? "closed" : kept;
    const waits = state_ === "waiting";
    const name = authorName(`bot:${bot}`);
    const page = [handover.title, handover.domain || handover.url].filter(Boolean).join(" · ");
    const title = waits ? "Browser needs you" : state_ === "done" ? `You gave ${name} its browser back` : "The browser was closed";
    const head = [handover.reason ? h("p", null, handover.reason) : null, page ? h("p", { class: "muted url" }, page) : null];
    if (!waits) {
      handovers.delete(handover.handover_id);
      return card("browser", title, head, h("div", { class: "actions" }, stateBadge(HANDOVER_WORDS[state_][0], HANDOVER_WORDS[state_][1])));
    }
    const parts = handoverParts(handover);
    // The chat is drawn anew around the field: the person goes on typing where they were.
    if (document.activeElement === parts.input) setTimeout(() => parts.input.focus(), 0);
    if (handover.screenshot_blob && parts.shot !== handover.screenshot_blob) {
      const before = parts.shot;
      parts.shot = handover.screenshot_blob;
      const pinned = nearBottom();
      blobUrl(parts.shot)
        .then((url) => {
          if (parts.shot !== handover.screenshot_blob) return;
          parts.img.src = url;
          parts.img.classList.remove("missing");
          if (pinned) toBottom();
          // The picture before it is not kept: there is a new one after every step.
          if (before && blobs.has(before)) {
            blobs.get(before).then((old) => URL.revokeObjectURL(old), () => {});
            blobs.delete(before);
          }
        })
        .catch(() => parts.img.classList.add("missing"));
    }
    const mask = h("button", { type: "button", class: "btn ghost small", "aria-pressed": String(!parts.masked), title: parts.masked ? "What you type is hidden. Tap to show it." : "What you type is shown. Tap to hide it." }, parts.masked ? "Show" : "Hide");
    mask.addEventListener("click", () => {
      parts.masked = !parts.masked;
      parts.input.setAttribute("type", parts.masked ? "password" : "text");
      mask.textContent = parts.masked ? "Show" : "Hide";
      mask.setAttribute("aria-pressed", String(!parts.masked));
    });
    const act = (action) => () => inBrowser(bot, () => handoverAct(bot, action));
    const done = () =>
      inBrowser(bot, async () => {
        const told = await api("browser.handover_done", { bot });
        parts.input.value = "";
        handoverNow(told.handover || Object.assign({}, handover, { state: "done" }));
        loadBrowser(bot);
      });
    const close = () =>
      inBrowser(bot, async () => {
        await api("browser.close", { bot });
        parts.input.value = "";
        handoverNow(Object.assign({}, handover, { state: "closed" }));
        loadBrowser(bot);
      });
    return card(
      "browser",
      title,
      head,
      h("div", { class: "handover-page" }, parts.img),
      h("div", { class: "handover-type" }, parts.input, mask, button("Send", () => parts.type(false), "small")),
      h(
        "div",
        { class: "actions handover-keys" },
        button("Enter", () => parts.enter(), "small"),
        button("Tab", act({ kind: "key", key: "Tab" }), "small"),
        button("Refresh", act({ kind: "refresh" }), "small"),
      ),
      h("p", { class: "muted handover-note" }, `What you tap and type here goes to the page alone. ${name} sees nothing of it, and goes on when you say you are done.`),
      h("div", { class: "actions" }, button("Close browser", close, "danger"), button("I'm done", done, "primary")),
    );
  }

  // Over the open chat of a bot whose browser is open: how it stands, and the way to end it. Nothing for one that is closed.
  function renderBrowser() {
    if (!convEl) return;
    const conv = state.conv || "";
    const bot = conv.startsWith("bot:") ? conv.slice(4) : null;
    const browser = bot ? state.browsers[bot] : null;
    if (!browser || !browser.running) return void fill(convEl.browser);
    const [word, tone] = BROWSER_WORDS[browser.handover ? "waiting" : "active"];
    const page = [browser.title, browser.domain].filter(Boolean).join(" · ");
    fill(
      convEl.browser,
      h("span", { class: "browser-name" }, "Browser"),
      stateBadge(word, tone),
      h("span", { class: "muted browser-page" }, page),
      browser.handover
        ? button(
            "I'm done",
            () =>
              inBrowser(bot, async () => {
                const told = await api("browser.handover_done", { bot });
                handoverNow(told.handover);
                await loadBrowser(bot);
              }),
            "primary small",
          )
        : null,
      button(
        "Close browser",
        () =>
          inBrowser(bot, async () => {
            await api("browser.close", { bot });
            if (browser.handover) handoverNow(Object.assign({}, browser.handover, { state: "closed" }));
            await loadBrowser(bot);
          }),
        "small",
      ),
    );
  }

  function entryView(entry) {
    const body = entry.body || {};
    const mine = entry.author === "user";
    const wrap = (inner, cls) => h("div", { class: `msg ${cls || (mine ? "me" : "them")}`, "data-id": entry.id }, inner);
    const meta = () => h("div", { class: "meta" }, mine ? null : `${authorName(entry.author)} · `, when(entry.at), body.edited ? " · edited" : "", body.delivery === "failed" ? " · not delivered" : "");
    switch (entry.kind) {
      case "text": {
        if (body.deleted) return wrap([h("div", { class: "bubble deleted" }, "Message deleted"), meta()]);
        const files = attachmentsView(body.attachments);
        if (!body.text && !files) return null;
        return wrap([h("div", { class: "bubble" }, prose(body.text), files), meta()]);
      }
      case "attachment":
        return wrap([h("div", { class: "bubble" }, body.text ? prose(body.text) : null, attachmentsView(body.attachments)), meta()]);
      case "tool":
        return wrap(h("div", { class: `tool tool-${body.status || "running"}` }, h("span", { class: "tool-name" }, body.name || "tool"), h("span", { class: "muted" }, body.status === "running" ? "running…" : body.status || "")), "note");
      case "card": {
        // A browser that the bot handed over: the page, and what the person does there.
        if (body.browser_handover && body.browser_handover.handover_id) return wrap(handoverCard(body.browser_handover), "wide");
        const rich = richCard(body);
        return rich ? wrap(rich, "wide") : null;
      }
      case "approval":
        return wrap(approvalCard(Object.assign({}, body, { id: entry.id, bot: entry.author.startsWith("bot:") ? entry.author.slice(4) : null, subagent: body.subagent && body.subagent.title })), "wide");
      case "choice":
        return wrap(choiceCard(Object.assign({}, body, { id: entry.id.replace(/^m-/, ""), bot: entry.author.startsWith("bot:") ? entry.author.slice(4) : null })), "wide");
      case "draft":
        return wrap(draftCard({ id: entry.id, kind: body.draft_kind, target: body.target, title: body.title, body: body.text, state: body.state, warning: body.warning }), "wide");
      case "system": {
        if (body.type === "routine") {
          if (body.state === "deleted") return wrap(h("div", { class: "notice" }, `Routine "${body.name || body.routine}" was deleted.`), "note");
          return wrap(routineCard({ id: body.routine, bot: body.bot, name: body.name, when: body.when, time_zone: body.time_zone, state: body.state, next_at: body.next_at, trigger: body.trigger, warning: body.warning }, body.actions || []), "wide");
        }
        if (body.type === "turn") {
          if (!body.outcome || body.outcome === "completed") return null;
          return wrap(h("div", { class: "notice" }, `Turn ${String(body.outcome).replace(/_/g, " ")}${body.error ? `: ${body.error}` : ""}`), "note");
        }
        if (body.type === "job") return wrap(card("job", body.title || "Background job", h("p", { class: "muted" }, `${body.harness || ""} · ${body.state || ""}`), body.text ? h("p", null, short(body.text, 400)) : null), "wide");
        return body.text ? wrap(h("div", { class: "notice" }, short(body.text, 600)), "note") : null;
      }
      default:
        return null;
    }
  }

  // Approvals, questions and drafts that wait

  function renderInbox() {
    if (!shell) return;
    const cards = [].concat(
      state.approvals.map((approval) => approvalCard(Object.assign({}, approval, { subagent: approval.subagent }))),
      state.choices.map((choice) => choiceCard(Object.assign({}, choice))),
      state.drafts.map((draft) => draftCard(Object.assign({}, draft))),
    );
    fill(
      shell.inbox,
      h("div", { class: "page-head" }, h("h1", null, "Approvals"), h("p", { class: "muted" }, "What your bots wait for: approvals, questions and drafts.")),
      cards.length ? h("div", { class: "cards" }, cards) : h("p", { class: "empty" }, "Nothing waits for you."),
    );
  }

  // Routines

  function renderRoutines() {
    if (!shell) return;
    const actions = (routine) => {
      if (routine.state === "proposed") return ["approve", "delete"];
      if (routine.state === "active") return ["pause", "run", "delete"];
      if (routine.state === "paused") return ["resume", "run", "delete"];
      return ["delete"];
    };
    fill(
      shell.routines,
      h("div", { class: "page-head" }, h("h1", null, "Routines"), h("p", { class: "muted" }, "What your bots do by themselves. New routines are made in a chat or on desktop.")),
      state.routines.length ? h("div", { class: "cards" }, state.routines.map((routine) => routineCard(routine, actions(routine)))) : h("p", { class: "empty" }, "No routines yet."),
    );
  }

  // Memory, to look at

  let memoryEl = null;

  function buildMemory() {
    const scopes = h("select", { class: "field", "aria-label": "Whose memory", onchange: () => ((state.memory.scope = scopes.value), loadMemory()) });
    const filter = h("input", { class: "field", type: "search", placeholder: "Filter", "aria-label": "Filter", oninput: () => ((state.memory.filter = filter.value), renderMemory()) });
    memoryEl = { scopes, results: h("div", { class: "cards" }) };
    fill(
      shell.memory,
      h("div", { class: "page-head" }, h("h1", null, "Memory"), h("p", { class: "muted" }, "What your bots remember. Read-only here; edit it on desktop.")),
      h("div", { class: "filters" }, scopes, filter),
      memoryEl.results,
    );
    renderMemoryScopes();
  }

  function renderMemoryScopes() {
    if (!memoryEl) return;
    const options = [["shared", "Shared facts"]].concat(state.bots.map((bot) => [bot.id, `${bot.name || bot.id}'s notes`]));
    if (!options.some(([value]) => value === state.memory.scope)) state.memory.scope = "shared";
    fill(memoryEl.scopes, options.map(([value, label]) => h("option", { value, selected: value === state.memory.scope }, label)));
  }

  function renderMemory() {
    if (!memoryEl) return;
    const memory = state.memory;
    const needle = memory.filter.trim().toLowerCase();
    const fits = (text) => !needle || String(text || "").toLowerCase().includes(needle);
    const facts = memory.facts.filter((fact) => fits(`${fact.text} ${fact.subject || ""} ${fact.category || ""}`));
    const notes = memory.text && fits(memory.text) ? card("notes", "Notes", h("div", { class: "notes" }, prose(memory.text))) : null;
    const cards = facts.map((fact) =>
      h(
        "article",
        { class: "card fact" },
        h("p", null, fact.text),
        h("div", { class: "card-foot" }, fact.category ? stateBadge(fact.category) : null, fact.subject ? h("span", { class: "muted" }, fact.subject) : null, fact.pending ? stateBadge("waits for review", "warn") : null, h("span", { class: "muted" }, when(fact.created_at))),
      ),
    );
    fill(memoryEl.results, memory.loading ? h("p", { class: "empty" }, "Loading…") : notes || cards.length ? [notes, cards] : h("p", { class: "empty" }, needle ? "Nothing matches." : "Nothing is remembered here yet."));
  }

  // Notifications

  async function pushState() {
    const set = (push) => {
      state.push = push;
      renderHeader();
    };
    if (!("serviceWorker" in navigator) || !("PushManager" in window) || !("Notification" in window)) return set(window.isSecureContext ? "unsupported" : "insecure");
    if (Notification.permission === "denied") return set("blocked");
    try {
      const registration = await navigator.serviceWorker.ready;
      const subscription = await registration.pushManager.getSubscription();
      if (subscription && Notification.permission === "granted") {
        await subscribeHere(subscription);
        return set("on");
      }
      set("off");
    } catch (_) {
      set("unsupported");
    }
  }

  async function subscribeHere(subscription) {
    const told = subscription.toJSON();
    if (!told.endpoint || !told.keys) throw new Error("The browser gave no address for notifications.");
    await api("push.subscribe", { endpoint: told.endpoint, keys: { p256dh: told.keys.p256dh, auth: told.keys.auth } });
  }

  async function pushOn() {
    const allowed = await Notification.requestPermission();
    if (allowed !== "granted") {
      state.push = allowed === "denied" ? "blocked" : "off";
      return renderHeader();
    }
    try {
      const registration = await navigator.serviceWorker.ready;
      const subscription = (await registration.pushManager.getSubscription()) || (await registration.pushManager.subscribe({ userVisibleOnly: true }));
      await subscribeHere(subscription);
      state.push = "on";
    } catch (_) {
      state.push = "unsupported";
      toast("This browser cannot be told by this desktop yet.");
    }
    renderHeader();
  }

  // Start

  if ("serviceWorker" in navigator && window.isSecureContext) {
    navigator.serviceWorker.register("/sw.js").catch(() => {});
  }
  document.addEventListener("visibilitychange", () => {
    if (!document.hidden && state.auth) readSoon();
  });
  window.addEventListener("storage", (event) => {
    // Signed out or paired in another tab.
    if (event.key === KEY) {
      state.auth = loadAuth();
      if (!state.auth) stopStream();
      render();
    }
  });
  setInterval(() => {
    if (state.auth && shell && !document.hidden) loadCards().catch(() => {});
  }, 30000);
  render();
})();
