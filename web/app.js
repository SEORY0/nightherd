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

  // Language: Korean or English. The English text is the key, so a text
  // without Korean is shown as it was written, and English never changes.

  const LANG_KEY = "nightherd.lang";
  const KO = {
    // Language
    "Language": "언어",
    "System": "시스템",
    // The gateway
    "This device was revoked or disconnected. Pair again from desktop.": "이 기기의 연결이 해제되었어요. 데스크톱에서 다시 페어링해 주세요.",
    "Your desktop cannot be reached right now.": "지금은 데스크톱에 연결할 수 없어요.",
    "The desktop answered {status}.": "데스크톱이 {status} 오류로 응답했어요.",
    "The file is not there any more.": "파일이 더 이상 없어요.",
    // Pairing
    "Pair this device": "이 기기 페어링",
    "That code is not valid any more. Codes work once and for ten minutes. Make a new one on desktop.": "이 코드는 더 이상 쓸 수 없어요. 코드는 한 번만, 10분 동안만 쓸 수 있어요. 데스크톱에서 새 코드를 만들어 주세요.",
    "Pairing code": "페어링 코드",
    "Device name": "기기 이름",
    "Connect this device to the bots on your desktop.": "이 기기를 데스크톱의 봇과 연결해요.",
    "On desktop, open Settings → Connected Devices and choose Pair a device, or run ": "데스크톱에서 설정 → 연결된 기기를 열고 기기 페어링을 선택하거나, 터미널에서 ",
    ". The code works once.": " 명령을 실행해 주세요. 코드는 한 번만 쓸 수 있어요.",
    // The shell
    "Sections": "메뉴",
    "Chats": "채팅",
    "Approvals": "승인",
    "Routines": "루틴",
    "Memory": "기억",
    "Notifications on": "알림 켜짐",
    "Turn on notifications": "알림 켜기",
    "Notifications blocked": "알림 차단됨",
    "Notifications need HTTPS": "알림은 HTTPS에서만 돼요",
    "Notifications unavailable": "알림을 쓸 수 없어요",
    "Notifications…": "알림…",
    "Connected": "연결됨",
    "Reconnecting": "다시 연결 중",
    "This device": "이 기기",
    "Sign out": "로그아웃",
    "Secrets and permissions are managed on desktop.": "시크릿과 권한은 데스크톱에서 관리해요.",
    "Sign out on this device? To shut it out for good, revoke it under Connected Devices on desktop.": "이 기기에서 로그아웃할까요? 완전히 차단하려면 데스크톱의 연결된 기기에서 연결을 해제해 주세요.",
    // Chats
    "Working": "작업 중",
    "Waiting for you": "확인이 필요해요",
    "Error": "오류",
    "Idle": "대기 중",
    "Not running": "실행 중 아님",
    "Unread": "읽지 않음",
    "new": "새 메시지",
    "bot": "봇",
    "{count} members": "멤버 {count}명",
    "Bots": "봇",
    "Rooms": "방",
    "Room": "방",
    "No bots yet. Create one on desktop.": "아직 봇이 없어요. 데스크톱에서 만들어 주세요.",
    "Choose a bot to read and write.": "봇을 골라 대화를 시작해 보세요.",
    "Message": "메시지",
    "Send": "보내기",
    "Attach a file": "파일 첨부",
    "Back to chats": "채팅 목록으로",
    "Stop": "멈춤",
    "Stopped {name}.": "{name} 봇을 멈췄어요.",
    "{name} had nothing to stop.": "{name} 봇은 멈출 작업이 없어요.",
    "{name} · uploading…": "{name} · 올리는 중…",
    "Remove {name}": "{name} 빼기",
    "larger than {size}": "{size}보다 커요",
    "could not be uploaded": "올리지 못했어요",
    "Wait for the upload to finish.": "파일을 다 올릴 때까지 기다려 주세요.",
    "This looks like it has a secret in it. Add secrets on desktop instead.": "시크릿이 들어 있는 것 같아요. 시크릿은 데스크톱에서 추가해 주세요.",
    "Show earlier messages": "이전 메시지 보기",
    "Nothing here yet. Say hello.": "아직 아무것도 없어요. 먼저 인사해 보세요.",
    "You": "나",
    "{id} (outside)": "{id} (외부)",
    "Background job": "백그라운드 작업",
    "Routine": "루틴",
    "image": "이미지",
    "{name} (not available)": "{name} (볼 수 없음)",
    "file": "파일",
    // Cards
    "approval": "승인",
    "question": "질문",
    "draft": "초안",
    "routine": "루틴",
    "link": "링크",
    "list": "목록",
    "progress": "진행",
    "handoff": "전달",
    "table": "표",
    "browser": "브라우저",
    "job": "작업",
    "notes": "노트",
    "Approval": "승인",
    "{name} asks to use {tool}": "{name} 봇이 {tool} 사용을 요청했어요",
    "{name} asks to use {tool} (in a background job)": "{name} 봇이 {tool} 사용을 요청했어요 (백그라운드 작업)",
    "a tool": "도구",
    "review: {by}": "검토: {by}",
    "safety": "안전",
    "Connected app: {plugin} · {grade}": "연결된 앱: {plugin} · {grade}",
    "Allow": "허용",
    "Deny": "거부",
    "This one can only be answered in the bot's terminal on desktop.": "이 요청은 데스크톱의 봇 터미널에서만 답할 수 있어요.",
    "Answer": "답하기",
    "Pick at least one.": "하나 이상 골라 주세요.",
    "Skip": "건너뛰기",
    "Draft": "초안",
    "To": "받는 곳",
    "Subject": "제목",
    "Kind": "종류",
    "check": "확인",
    "Discard": "버리기",
    "Approve": "승인",
    "Pause": "일시 중지",
    "Resume": "다시 시작",
    "Run now": "지금 실행",
    "Delete": "삭제",
    "Routine approved.": "루틴을 승인했어요.",
    "Routine paused.": "루틴을 일시 중지했어요.",
    "Routine resumed.": "루틴을 다시 시작했어요.",
    "Routine started.": "루틴을 실행했어요.",
    "Routine deleted.": "루틴을 삭제했어요.",
    "Delete the routine \"{name}\"?": "\"{name}\" 루틴을 삭제할까요?",
    "Bot": "봇",
    "Trigger": "트리거",
    "Schedule": "일정",
    "Next": "다음 실행",
    "Last run": "마지막 실행",
    "note": "참고",
    "To {name}": "받는 이: {name}",
    // A bot's browser
    "Active": "사용 중",
    "Closed": "닫힘",
    "Done": "완료",
    "Type into the page": "페이지에 입력",
    "The page in the bot's browser. Tap where you would tap on it.": "봇의 브라우저에 열린 페이지예요. 누르고 싶은 곳을 탭해 주세요.",
    "The page's picture is not ready yet. Refresh and try again.": "페이지 화면이 아직 준비되지 않았어요. 새로 고침한 뒤 다시 시도해 주세요.",
    "Browser needs you": "브라우저를 확인해 주세요",
    "You gave {name} its browser back": "{name} 봇에게 브라우저를 돌려줬어요",
    "The browser was closed": "브라우저가 닫혔어요",
    "What you type is hidden. Tap to show it.": "입력한 내용이 가려져 있어요. 탭하면 보여요.",
    "What you type is shown. Tap to hide it.": "입력한 내용이 보이고 있어요. 탭하면 가려요.",
    "Show": "보임",
    "Hide": "숨김",
    "Refresh": "새로 고침",
    "What you tap and type here goes to the page alone. {name} sees nothing of it, and goes on when you say you are done.": "여기서 누르고 입력한 내용은 페이지에만 전달돼요. {name} 봇은 그 내용을 볼 수 없고, 끝났다고 알려 주면 이어서 작업해요.",
    "Close browser": "브라우저 닫기",
    "I'm done": "끝났어요",
    "Browser": "브라우저",
    // Entries
    " · edited": " · 수정됨",
    " · not delivered": " · 전송 실패",
    "Message deleted": "삭제된 메시지예요",
    "tool": "도구",
    "running…": "실행 중…",
    "Routine \"{name}\" was deleted.": "\"{name}\" 루틴이 삭제되었어요.",
    "Turn {outcome}": "응답 {outcome}",
    // Pages
    "What your bots wait for: approvals, questions and drafts.": "봇이 기다리고 있는 승인, 질문, 초안이에요.",
    "Nothing waits for you.": "확인할 것이 없어요.",
    "What your bots do by themselves. New routines are made in a chat or on desktop.": "봇이 알아서 하는 일이에요. 새 루틴은 채팅이나 데스크톱에서 만들 수 있어요.",
    "No routines yet.": "아직 루틴이 없어요.",
    "Whose memory": "누구의 기억",
    "Filter": "필터",
    "What your bots remember. Read-only here; edit it on desktop.": "봇이 기억하는 내용이에요. 여기서는 볼 수만 있고, 수정은 데스크톱에서 해요.",
    "Shared facts": "공유 기억",
    "{name}'s notes": "{name}의 노트",
    "Notes": "노트",
    "Loading…": "불러오는 중…",
    "Nothing matches.": "일치하는 항목이 없어요.",
    "Nothing is remembered here yet.": "아직 기억한 내용이 없어요.",
    // Notifications
    "The browser gave no address for notifications.": "브라우저에서 알림 주소를 받지 못했어요.",
    "This browser cannot be told by this desktop yet.": "이 데스크톱은 아직 이 브라우저로 알림을 보낼 수 없어요.",
  };
  // Words the desktop says as they are (the state of a card, a routine, a
  // tool, a turn). Shown in Korean when known, and as they came otherwise.
  const KO_WORDS = {
    pending: "대기 중",
    open: "대기 중",
    proposed: "제안됨",
    allowed: "허용됨",
    sent: "보냄",
    answered: "답함",
    active: "켜짐",
    done: "완료",
    denied: "거부됨",
    failed: "실패",
    unsure: "불확실",
    expired: "만료됨",
    paused: "일시 중지됨",
    discarded: "버림",
    skipped: "건너뜀",
    closed: "닫힘",
    completed: "완료",
    deleted: "삭제됨",
    running: "실행 중",
    queued: "대기 중",
    error: "오류",
    cancelled: "취소됨",
    canceled: "취소됨",
    interrupted: "중단됨",
    stopped: "멈춤",
    "timed out": "시간 초과",
    "waits for review": "검토 대기 중",
  };
  const own = (words, key) => Object.prototype.hasOwnProperty.call(words, key);

  // The language to show: the one that was chosen, or the browser's.
  function detectLocale(pref, nav) {
    if (pref === "ko" || pref === "en") return pref;
    const told = nav && (nav.language || (Array.isArray(nav.languages) && nav.languages[0]));
    return typeof told === "string" && told.toLowerCase().startsWith("ko") ? "ko" : "en";
  }

  function loadLang() {
    try {
      const kept = localStorage.getItem(LANG_KEY);
      return kept === "ko" || kept === "en" ? kept : "system";
    } catch (_) {
      return "system";
    }
  }

  // `missing`: the texts that were asked for in Korean and have none.
  const i18n = { pref: loadLang(), locale: "en", missing: new Set() };
  const browserSays = () => (typeof navigator === "undefined" ? null : navigator);
  i18n.locale = detectLocale(i18n.pref, browserSays());

  // A text in the language shown, with `{name}` filled in from `vars`.
  function t(key, vars) {
    let text = key;
    if (i18n.locale === "ko") {
      if (own(KO, key)) text = KO[key];
      else i18n.missing.add(key);
    }
    if (!vars) return text;
    return text.replace(/\{(\w+)\}/g, (all, name) => (own(vars, name) ? String(vars[name]) : all));
  }

  function word(text) {
    return i18n.locale === "ko" && own(KO_WORDS, text) ? KO_WORDS[text] : text;
  }

  function applyLang() {
    i18n.locale = detectLocale(i18n.pref, browserSays());
    if (document.documentElement) document.documentElement.lang = i18n.locale;
  }

  // "system", "ko" or "en": kept on this device, and shown at once.
  function setLang(pref) {
    i18n.pref = pref === "ko" || pref === "en" ? pref : "system";
    try {
      if (i18n.pref === "system") localStorage.removeItem(LANG_KEY);
      else localStorage.setItem(LANG_KEY, i18n.pref);
    } catch (_) {
      // Private browsing: the choice lasts until the page is closed.
    }
    relocalize();
  }

  // Everything that is on the page, drawn anew in the language shown. What is being written stays.
  function relocalize() {
    applyLang();
    if (!state.auth || !shell) return render();
    shell.nav.setAttribute("aria-label", t("Sections"));
    const written = convEl ? convEl.text.value : "";
    buildMemory();
    renderConv();
    if (convEl) convEl.text.value = written;
    renderList();
    renderLive();
    render();
  }

  function langPicker() {
    const options = [["system", t("System")], ["ko", "한국어"], ["en", "English"]];
    const pick = h(
      "select",
      { class: "field lang-pick", "aria-label": t("Language"), title: t("Language"), onchange: () => setLang(pick.value) },
      options.map(([value, label]) => h("option", { value, selected: value === i18n.pref }, label)),
    );
    return pick;
  }

  if (typeof window !== "undefined") window.nightherdI18n = { KO, KO_WORDS, detectLocale, t, word, setLang, state: i18n };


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
    return date.toLocaleString(i18n.pref === "system" ? undefined : i18n.locale, options);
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
      throw new ApiError(t("Your desktop cannot be reached right now."), "offline", 0);
    }
    if (response.status === 401 && state.auth && path !== "/api/pair") {
      revoked();
      throw new ApiError(t(REVOKED), "unauthorized", 401);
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
      const message = (body && body.error) || t("The desktop answered {status}.", { status: response.status });
      throw new ApiError(message, body && body.code, response.status);
    }
    return body;
  }

  // The bytes of an attachment, as an address of this page alone.
  async function blobUrl(id) {
    if (blobs.has(id)) return blobs.get(id);
    const loading = (async () => {
      const response = await request(`/blob/${encodeURIComponent(id)}`, { method: "GET" });
      if (!response.ok) throw new ApiError(t("The file is not there any more."), "not_found", response.status);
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
        // Newer than an answer to `browser.status` that is still on its way.
        browserMoved(event.bot);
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

  let pairing = null;

  function pairingScreen() {
    const query = new URLSearchParams(location.search);
    // What was typed stays when the page is drawn anew in another language.
    const typed = pairing ? { code: pairing.code.value, name: pairing.name.value } : null;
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
      value: (typed && typed.code) || query.get("pair") || "",
    });
    const name = h("input", { id: "pair-name", name: "name", class: "field", maxlength: 64, value: (typed && typed.name) || (narrow ? "Phone" : "Browser"), required: true });
    pairing = { code, name };
    const error = h("p", { class: "form-error", role: "alert" });
    const submit = h("button", { type: "submit", class: "btn primary wide" }, t("Pair this device"));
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
            pairing = null;
            // The code is used up: it does not stay in the address or the history.
            history.replaceState(null, "", location.pathname);
            render();
          } catch (e) {
            error.textContent =
              e.code === "invalid_code"
                ? t("That code is not valid any more. Codes work once and for ten minutes. Make a new one on desktop.")
                : e.message;
            submit.disabled = false;
          }
        },
      },
      h("label", { for: "pair-code" }, t("Pairing code")),
      code,
      h("label", { for: "pair-name" }, t("Device name")),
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
        h("p", { class: "muted" }, t("Connect this device to the bots on your desktop.")),
        state.banner ? h("p", { class: "banner", role: "alert" }, t(state.banner)) : null,
        form,
        h(
          "p",
          { class: "hint" },
          t("On desktop, open Settings → Connected Devices and choose Pair a device, or run "),
          h("code", null, "nightherd-botd remote pair"),
          t(". The code works once."),
        ),
        h("p", { class: "pair-lang" }, langPicker()),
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
      nav: h("nav", { class: "nav", "aria-label": t("Sections") }),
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
      on: t("Notifications on"),
      off: t("Turn on notifications"),
      blocked: t("Notifications blocked"),
      insecure: t("Notifications need HTTPS"),
      unsupported: t("Notifications unavailable"),
      unknown: t("Notifications…"),
    };
    const push = state.push === "off" ? button(pushLabels.off, acting(pushOn), "ghost small") : h("span", { class: `pill quiet push-${state.push}` }, pushLabels[state.push]);
    fill(
      shell.header,
      h("div", { class: "brand" }, h("img", { src: "/icon.svg", alt: "", width: 28, height: 28 }), h("strong", null, "Nightherd")),
      h("span", { class: `pill ${state.connected ? "ok" : "warn"}`, role: "status" }, h("i", { class: "dot" }), state.connected ? t("Connected") : t("Reconnecting")),
      h("span", { class: "spacer" }),
      h("span", { class: "device", title: t("This device") }, state.auth.name || t("This device")),
      push,
      langPicker(),
      button(t("Sign out"), signOut, "ghost small"),
      h("p", { class: "desk-note" }, t("Secrets and permissions are managed on desktop.")),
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
          h("span", { class: "nav-label" }, t(label)),
          tab === "inbox" && waiting ? h("span", { class: "badge" }, String(waiting)) : null,
        ),
      ),
    );
  }

  async function signOut() {
    if (!window.confirm(t("Sign out on this device? To shut it out for good, revoke it under Connected Devices on desktop."))) return;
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
    if (told === "working") return ["working", t("Working")];
    if (told === "waiting" || told === "blocked") return ["waiting", t("Waiting for you")];
    if (told === "error") return ["error", t("Error")];
    if (told === "idle" || told === "done") return ["idle", t("Idle")];
    return ["off", t("Not running")];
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
        unread(conv) ? h("span", { class: "badge", "aria-label": t("Unread") }, t("new")) : null,
      );
    const bots = state.bots.map((bot) => {
      const [kind, label] = statusOf(bot);
      const last = bot.last && bot.last.text ? short(bot.last.text.replace(/\s+/g, " "), 80) : "";
      return row(`bot:${bot.id}`, bot.name || bot.id, `${bot.harness || t("bot")} · ${label}`, h("i", { class: `dot status-${kind}`, title: label }), last);
    });
    const rooms = state.rooms.map((room) => {
      const last = room.last && room.last.text ? short(room.last.text.replace(/\s+/g, " "), 80) : "";
      return row(`room:${room.id}`, room.name || room.id, t("{count} members", { count: (room.members || []).length }), h("i", { class: "dot room-dot" }), last);
    });
    fill(
      shell.list,
      state.error ? h("p", { class: "banner" }, state.error) : null,
      h("h2", { class: "list-head" }, t("Bots")),
      bots.length ? bots : h("p", { class: "empty" }, t("No bots yet. Create one on desktop.")),
      rooms.length ? [h("h2", { class: "list-head" }, t("Rooms")), rooms] : null,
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
      fill(shell.conv, h("div", { class: "conv-empty" }, h("img", { src: "/icon.svg", alt: "", width: 64, height: 64 }), h("p", null, t("Choose a bot to read and write."))));
      return;
    }
    const conv = state.conv;
    const text = h("textarea", { class: "composer-text", rows: 1, placeholder: t("Message"), "aria-label": t("Message"), enterkeyhint: "send" });
    const file = h("input", { type: "file", multiple: true, class: "hidden", onchange: () => attach(file) });
    const send = h("button", { type: "submit", class: "btn primary" }, t("Send"));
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
        h("button", { type: "button", class: "btn ghost icon-btn", title: t("Attach a file"), "aria-label": t("Attach a file"), onclick: () => file.click() }, h("span", { class: "nav-icon icon-attach", "aria-hidden": "true" })),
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
    const [kind, label] = bot ? statusOf(bot) : ["room", t("Room")];
    fill(
      convEl.head,
      h("button", { type: "button", class: "btn ghost back", "aria-label": t("Back to chats"), onclick: closeConv }, "‹"),
      h("i", { class: `dot ${bot ? `status-${kind}` : "room-dot"}` }),
      h("div", { class: "conv-title" }, h("strong", null, convName(conv)), h("span", { class: "muted" }, bot ? `${bot.harness || t("bot")} · ${label}` : label)),
      bot
        ? button(
            t("Stop"),
            acting(async () => {
              const stopped = await api("bot.stop", { bot: bot.id });
              toast(t(stopped.stopped ? "Stopped {name}." : "{name} had nothing to stop.", { name: bot.name || bot.id }));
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
          one.id ? one.name : one.error ? `${one.name}: ${one.error}` : t("{name} · uploading…", { name: one.name }),
          h(
            "button",
            {
              type: "button",
              class: "chip-x",
              "aria-label": t("Remove {name}", { name: one.name }),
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
        if (file.size > MAX_UPLOAD_BYTES) throw new ApiError(t("larger than {size}", { size: size(MAX_UPLOAD_BYTES) }), "too_large", 413);
        const response = await request(`/api/blob.put?name=${encodeURIComponent(one.name)}`, {
          method: "POST",
          headers: { "Content-Type": "application/octet-stream" },
          body: file,
        });
        const body = await response.json().catch(() => null);
        if (!response.ok || !body || !body.attachment) throw new ApiError((body && body.error) || t("could not be uploaded"), body && body.code, response.status);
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
    if (state.pending.some((one) => !one.id && !one.error)) return toast(t("Wait for the upload to finish."));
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
      toast(e.code === "secret_found" ? t("This looks like it has a secret in it. Add secrets on desktop instead.") : e.message);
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
      working ? h("div", { class: "msg them" }, h("div", { class: "bubble typing" }, parts.length ? prose(parts.join("\n\n")) : null, h("span", { class: "dots", "aria-label": t("Working") }, h("i"), h("i"), h("i")))) : null,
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
      state.more ? h("div", { class: "older" }, button(t("Show earlier messages"), acting(loadOlder), "ghost small")) : null,
      shown.length ? shown : h("p", { class: "empty" }, t("Nothing here yet. Say hello.")),
    );
    if (near) toBottom();
  }

  function authorName(author) {
    if (author === "user") return t("You");
    const [kind, id] = [author.slice(0, author.indexOf(":")), author.slice(author.indexOf(":") + 1)];
    if (kind === "bot") {
      const bot = state.bots.find((known) => known.id === id);
      return bot ? bot.name || id : id;
    }
    if (kind === "channel") return t("{id} (outside)", { id });
    if (kind === "task") return t("Background job");
    if (kind === "routine") return t("Routine");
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
          const img = h("img", { class: "shot", alt: one.name || t("image"), loading: "lazy" });
          if (one.width && one.height) img.style.aspectRatio = `${one.width} / ${one.height}`;
          // Once it has its height, a chat that was at its end stays there.
          const pinned = nearBottom();
          img.addEventListener("load", () => pinned && toBottom());
          blobUrl(one.id)
            .then((url) => {
              img.src = url;
            })
            .catch(() => {
              img.alt = t("{name} (not available)", { name: one.name || t("image") });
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
          h("span", { class: "file-name" }, one.name || t("file")),
          h("span", { class: "muted" }, size(one.bytes)),
        );
      }),
    );
  }

  function card(kind, title, ...children) {
    return h("article", { class: `card card-${kind}` }, h("header", { class: "card-head" }, h("span", { class: "card-kind" }, t(kind)), title ? h("strong", null, title) : null), children);
  }

  function stateBadge(text, tone, asIs) {
    const said = String(text || "").replace(/_/g, " ");
    return h("span", { class: `tag ${tone || ""}`.trim() }, asIs ? said : word(said));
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
      approval.title || approval.tool || t("Approval"),
      approval.bot ? h("p", { class: "muted" }, t(approval.subagent ? "{name} asks to use {tool} (in a background job)" : "{name} asks to use {tool}", { name: authorName(`bot:${approval.bot}`), tool: approval.tool || t("a tool") })) : null,
      approval.reason ? h("p", null, approval.reason) : null,
      args ? h("pre", { class: "code" }, args) : null,
      review && review.reason ? h("p", { class: "review" }, h("span", { class: "tag warn" }, t("review: {by}", { by: review.by || t("safety") })), " ", review.reason) : null,
      approval.connector ? h("p", { class: "muted" }, t("Connected app: {plugin} · {grade}", { plugin: approval.connector.plugin, grade: approval.connector.grade || "" })) : null,
      answerable
        ? h("div", { class: "actions" }, button(t("Allow"), decide(true), "primary"), button(t("Deny"), decide(false), "danger"))
        : pending
          ? h("p", { class: "muted" }, t("This one can only be answered in the bot's terminal on desktop."))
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
                  t("Answer"),
                  (event) => (chosen.size ? answer(Array.from(chosen).sort((a, b) => a - b))(event) : toast(t("Pick at least one."))),
                  "primary",
                )
              : null,
            button(
              t("Skip"),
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
      draft.title || draft.kind || t("Draft"),
      h("dl", { class: "facts" }, h("dt", null, t("To")), h("dd", null, draft.target || "—"), draft.title ? [h("dt", null, t("Subject")), h("dd", null, draft.title)] : null, draft.kind ? [h("dt", null, t("Kind")), h("dd", null, draft.kind)] : null),
      h("div", { class: "draft-body" }, prose(draft.body)),
      draft.warning ? h("p", { class: "review" }, h("span", { class: "tag warn" }, t("check")), " ", draft.warning) : null,
      waits ? h("div", { class: "actions" }, button(t("Send"), act("draft.send", "sent"), "primary"), button(t("Discard"), act("draft.discard", "discarded"), "danger")) : h("div", { class: "actions" }, stateBadge(draft.state, TONES[draft.state])),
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
      approve: () => button(t("Approve"), act("routine.approve", t("Routine approved.")), "primary"),
      pause: () => button(t("Pause"), act("routine.pause", t("Routine paused.")), ""),
      resume: () => button(t("Resume"), act("routine.resume", t("Routine resumed.")), "primary"),
      run: () => button(t("Run now"), act("routine.run", t("Routine started.")), ""),
      delete: () =>
        button(
          t("Delete"),
          (event) => {
            if (window.confirm(t("Delete the routine \"{name}\"?", { name: routine.name || routine.id }))) act("routine.delete", t("Routine deleted."))(event);
          },
          "danger",
        ),
    };
    return h("div", { class: "actions" }, actions.filter((name) => all[name]).map((name) => all[name]()));
  }

  function routineCard(routine, actions) {
    const run = routine.last_run;
    const outcome = run ? `${word(run.state)}${run.error ? `: ${run.error}` : run.answer ? `: ${short(run.answer.replace(/\s+/g, " "), 160)}` : ""}` : "";
    return card(
      "routine",
      routine.name || routine.id,
      h(
        "dl",
        { class: "facts" },
        h("dt", null, t("Bot")),
        h("dd", null, authorName(`bot:${routine.bot}`)),
        h("dt", null, routine.trigger ? t("Trigger") : t("Schedule")),
        h("dd", null, h("code", null, routine.when || ""), routine.time_zone ? ` ${routine.time_zone}` : ""),
        routine.next_at ? [h("dt", null, t("Next")), h("dd", null, when(routine.next_at))] : null,
        run ? [h("dt", null, t("Last run")), h("dd", null, `${when(run.updated_at || run.created_at)} · ${outcome}`)] : null,
      ),
      routine.warning ? h("p", { class: "review" }, h("span", { class: "tag warn" }, t("note")), " ", routine.warning) : null,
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
        return card("handoff", t("To {name}", { name: rich.to || "" }), h("p", null, rich.what));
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

  // By bot: how often something happened to its browser, by an event or by what the person did here. It only grows. An
  // answer to `browser.status` is kept only while the count is the one it was asked with: one asked for before a handover
  // began, and answered after it, would otherwise take the card's buttons away while the person still has the browser.
  const browserEpochs = {};
  function browserMoved(bot) {
    browserEpochs[bot] = (browserEpochs[bot] || 0) + 1;
    return browserEpochs[bot];
  }

  async function loadBrowser(bot, again = 2) {
    const began = browserEpochs[bot] || 0;
    let told;
    try {
      told = await api("browser.status", { bot });
    } catch (_) {
      // A desktop from before bots had browsers.
      return;
    }
    if ((browserEpochs[bot] || 0) !== began) {
      // Something happened to the browser while this was asked: the answer is older than what is known. Asked once more,
      // so that what the person did here is followed by how the desktop has it now.
      if (again > 0) await loadBrowser(bot, again - 1);
      return;
    }
    state.browsers[bot] = told.browser || null;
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
    browserMoved(bot);
    const view = await api("browser.handover_action", { bot, action });
    browserMoved(bot);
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
      const input = h("input", { type: "password", class: "field handover-text", placeholder: t("Type into the page"), "aria-label": t("Type into the page"), autocomplete: "off", autocapitalize: "off", autocorrect: "off", spellcheck: "false", enterkeyhint: "send" });
      const img = h("img", { class: "shot handover-shot", alt: t("The page in the bot's browser. Tap where you would tap on it.") });
      parts = { input, img, shot: null, masked: true };
      handovers.set(handover.handover_id, parts);
      // A tap on the picture is a click on the page there. How large the page is the desktop says with every picture.
      img.addEventListener("click", (event) =>
        inBrowser(bot, async () => {
          if (!state.viewports[bot]) await handoverAct(bot, { kind: "refresh" });
          const at = pagePoint(event, img, state.viewports[bot]);
          if (!at) throw new Error(t("The page's picture is not ready yet. Refresh and try again."));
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
    const title = waits ? t("Browser needs you") : state_ === "done" ? t("You gave {name} its browser back", { name }) : t("The browser was closed");
    const head = [handover.reason ? h("p", null, handover.reason) : null, page ? h("p", { class: "muted url" }, page) : null];
    if (!waits) {
      handovers.delete(handover.handover_id);
      return card("browser", title, head, h("div", { class: "actions" }, stateBadge(t(HANDOVER_WORDS[state_][0]), HANDOVER_WORDS[state_][1], true)));
    }
    const parts = handoverParts(handover);
    // The field and the picture are kept from one drawing to the next: their words follow the language.
    for (const name of ["placeholder", "aria-label"]) parts.input.setAttribute(name, t("Type into the page"));
    parts.img.setAttribute("alt", t("The page in the bot's browser. Tap where you would tap on it."));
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
    const mask = h("button", { type: "button", class: "btn ghost small", "aria-pressed": String(!parts.masked), title: parts.masked ? t("What you type is hidden. Tap to show it.") : t("What you type is shown. Tap to hide it.") }, parts.masked ? t("Show") : t("Hide"));
    mask.addEventListener("click", () => {
      parts.masked = !parts.masked;
      parts.input.setAttribute("type", parts.masked ? "password" : "text");
      mask.textContent = parts.masked ? t("Show") : t("Hide");
      mask.setAttribute("title", parts.masked ? t("What you type is hidden. Tap to show it.") : t("What you type is shown. Tap to hide it."));
      mask.setAttribute("aria-pressed", String(!parts.masked));
    });
    const act = (action) => () => inBrowser(bot, () => handoverAct(bot, action));
    const done = () =>
      inBrowser(bot, async () => {
        browserMoved(bot);
        const told = await api("browser.handover_done", { bot });
        browserMoved(bot);
        parts.input.value = "";
        handoverNow(told.handover || Object.assign({}, handover, { state: "done" }));
        loadBrowser(bot);
      });
    const close = () =>
      inBrowser(bot, async () => {
        browserMoved(bot);
        await api("browser.close", { bot });
        browserMoved(bot);
        parts.input.value = "";
        handoverNow(Object.assign({}, handover, { state: "closed" }));
        loadBrowser(bot);
      });
    return card(
      "browser",
      title,
      head,
      h("div", { class: "handover-page" }, parts.img),
      h("div", { class: "handover-type" }, parts.input, mask, button(t("Send"), () => parts.type(false), "small")),
      h(
        "div",
        { class: "actions handover-keys" },
        button("Enter", () => parts.enter(), "small"),
        button("Tab", act({ kind: "key", key: "Tab" }), "small"),
        button(t("Refresh"), act({ kind: "refresh" }), "small"),
      ),
      h("p", { class: "muted handover-note" }, t("What you tap and type here goes to the page alone. {name} sees nothing of it, and goes on when you say you are done.", { name })),
      h("div", { class: "actions" }, button(t("Close browser"), close, "danger"), button(t("I'm done"), done, "primary")),
    );
  }

  // Over the open chat of a bot whose browser is open: how it stands, and the way to end it. Nothing for one that is closed.
  function renderBrowser() {
    if (!convEl) return;
    const conv = state.conv || "";
    const bot = conv.startsWith("bot:") ? conv.slice(4) : null;
    const browser = bot ? state.browsers[bot] : null;
    if (!browser || !browser.running) return void fill(convEl.browser);
    const [said, tone] = BROWSER_WORDS[browser.handover ? "waiting" : "active"];
    const page = [browser.title, browser.domain].filter(Boolean).join(" · ");
    fill(
      convEl.browser,
      h("span", { class: "browser-name" }, t("Browser")),
      stateBadge(t(said), tone, true),
      h("span", { class: "muted browser-page" }, page),
      browser.handover
        ? button(
            t("I'm done"),
            () =>
              inBrowser(bot, async () => {
                browserMoved(bot);
                const told = await api("browser.handover_done", { bot });
                browserMoved(bot);
                handoverNow(told.handover);
                await loadBrowser(bot);
              }),
            "primary small",
          )
        : null,
      button(
        t("Close browser"),
        () =>
          inBrowser(bot, async () => {
            browserMoved(bot);
            await api("browser.close", { bot });
            browserMoved(bot);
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
    const meta = () => h("div", { class: "meta" }, mine ? null : `${authorName(entry.author)} · `, when(entry.at), body.edited ? t(" · edited") : "", body.delivery === "failed" ? t(" · not delivered") : "");
    switch (entry.kind) {
      case "text": {
        if (body.deleted) return wrap([h("div", { class: "bubble deleted" }, t("Message deleted")), meta()]);
        const files = attachmentsView(body.attachments);
        if (!body.text && !files) return null;
        return wrap([h("div", { class: "bubble" }, prose(body.text), files), meta()]);
      }
      case "attachment":
        return wrap([h("div", { class: "bubble" }, body.text ? prose(body.text) : null, attachmentsView(body.attachments)), meta()]);
      case "tool":
        return wrap(h("div", { class: `tool tool-${body.status || "running"}` }, h("span", { class: "tool-name" }, body.name || t("tool")), h("span", { class: "muted" }, body.status === "running" ? t("running…") : word(body.status || ""))), "note");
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
          if (body.state === "deleted") return wrap(h("div", { class: "notice" }, t("Routine \"{name}\" was deleted.", { name: body.name || body.routine })), "note");
          return wrap(routineCard({ id: body.routine, bot: body.bot, name: body.name, when: body.when, time_zone: body.time_zone, state: body.state, next_at: body.next_at, trigger: body.trigger, warning: body.warning }, body.actions || []), "wide");
        }
        if (body.type === "turn") {
          if (!body.outcome || body.outcome === "completed") return null;
          return wrap(h("div", { class: "notice" }, `${t("Turn {outcome}", { outcome: word(String(body.outcome).replace(/_/g, " ")) })}${body.error ? `: ${body.error}` : ""}`), "note");
        }
        if (body.type === "job") return wrap(card("job", body.title || t("Background job"), h("p", { class: "muted" }, `${body.harness || ""} · ${word(body.state || "")}`), body.text ? h("p", null, short(body.text, 400)) : null), "wide");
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
      h("div", { class: "page-head" }, h("h1", null, t("Approvals")), h("p", { class: "muted" }, t("What your bots wait for: approvals, questions and drafts."))),
      cards.length ? h("div", { class: "cards" }, cards) : h("p", { class: "empty" }, t("Nothing waits for you.")),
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
      h("div", { class: "page-head" }, h("h1", null, t("Routines")), h("p", { class: "muted" }, t("What your bots do by themselves. New routines are made in a chat or on desktop."))),
      state.routines.length ? h("div", { class: "cards" }, state.routines.map((routine) => routineCard(routine, actions(routine)))) : h("p", { class: "empty" }, t("No routines yet.")),
    );
  }

  // Memory, to look at

  let memoryEl = null;

  function buildMemory() {
    const scopes = h("select", { class: "field", "aria-label": t("Whose memory"), onchange: () => ((state.memory.scope = scopes.value), loadMemory()) });
    const filter = h("input", { class: "field", type: "search", placeholder: t("Filter"), "aria-label": t("Filter"), value: state.memory.filter || null, oninput: () => ((state.memory.filter = filter.value), renderMemory()) });
    memoryEl = { scopes, results: h("div", { class: "cards" }) };
    fill(
      shell.memory,
      h("div", { class: "page-head" }, h("h1", null, t("Memory")), h("p", { class: "muted" }, t("What your bots remember. Read-only here; edit it on desktop."))),
      h("div", { class: "filters" }, scopes, filter),
      memoryEl.results,
    );
    renderMemoryScopes();
  }

  function renderMemoryScopes() {
    if (!memoryEl) return;
    const options = [["shared", t("Shared facts")]].concat(state.bots.map((bot) => [bot.id, t("{name}'s notes", { name: bot.name || bot.id })]));
    if (!options.some(([value]) => value === state.memory.scope)) state.memory.scope = "shared";
    fill(memoryEl.scopes, options.map(([value, label]) => h("option", { value, selected: value === state.memory.scope }, label)));
  }

  function renderMemory() {
    if (!memoryEl) return;
    const memory = state.memory;
    const needle = memory.filter.trim().toLowerCase();
    const fits = (text) => !needle || String(text || "").toLowerCase().includes(needle);
    const facts = memory.facts.filter((fact) => fits(`${fact.text} ${fact.subject || ""} ${fact.category || ""}`));
    const notes = memory.text && fits(memory.text) ? card("notes", t("Notes"), h("div", { class: "notes" }, prose(memory.text))) : null;
    const cards = facts.map((fact) =>
      h(
        "article",
        { class: "card fact" },
        h("p", null, fact.text),
        h("div", { class: "card-foot" }, fact.category ? stateBadge(fact.category, "", true) : null, fact.subject ? h("span", { class: "muted" }, fact.subject) : null, fact.pending ? stateBadge("waits for review", "warn") : null, h("span", { class: "muted" }, when(fact.created_at))),
      ),
    );
    fill(memoryEl.results, memory.loading ? h("p", { class: "empty" }, t("Loading…")) : notes || cards.length ? [notes, cards] : h("p", { class: "empty" }, needle ? t("Nothing matches.") : t("Nothing is remembered here yet.")));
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
    if (!told.endpoint || !told.keys) throw new Error(t("The browser gave no address for notifications."));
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
      toast(t("This browser cannot be told by this desktop yet."));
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
    // Another language was chosen in another tab.
    if (event.key === LANG_KEY) {
      i18n.pref = loadLang();
      relocalize();
    }
  });
  setInterval(() => {
    if (state.auth && shell && !document.hidden) loadCards().catch(() => {});
  }, 30000);
  applyLang();
  render();
})();
