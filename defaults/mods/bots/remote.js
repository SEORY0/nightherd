// How the person's other devices reach the bots, as far as the window shows
// it: the gateway and where it listens, a code for one new device, the devices
// that are paired, and the webhooks that routines follow. `host` is the Bots
// view, `ui` is what gpui gives. A pairing code and a webhook's secret are
// shown once, here and nowhere else: they are never part of a notice or of a
// command, and they are gone when the page is left.

import { tr } from "./i18n.js";
import { WIDE, ago, entry, label, line, link, lit, plate, toggle, under, until } from "./look.js";

const I = (name) => `mods/workspace-chrome/${name}.svg`;
/** Where the gateway listens until the person says otherwise. */
const BIND = "127.0.0.1", PORT = 7420;

// Addresses

const bare = (bind) => String(bind ?? "").trim().replace(/^\[(.*)\]$/, "$1").toLowerCase();
/** The four numbers of an IPv4 address, or null. */
function v4(text) {
  const parts = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(text)?.slice(1).map(Number);
  return parts && parts.every((n) => n <= 255) ? parts : null;
}

/**
 * Who reaches an address the gateway may listen on: "loopback" (this computer
 * alone), "tailnet" or "private". Null for what the daemon refuses (settings.rs:
 * private_bind): every address at once, a public one, a name.
 */
export function reachOf(bind) {
  const text = bare(bind), ip = v4(text) ?? v4(text.replace(/^::ffff:/, ""));
  if (text === "localhost" || text === "::1") return "loopback";
  if (ip) {
    const [a, b] = ip;
    if (a === 127) return "loopback";
    if (a === 100 && (b & 0xc0) === 64) return "tailnet";
    return a === 10 || (a === 172 && (b & 0xf0) === 16) || (a === 192 && b === 168) ? "private" : null;
  }
  // As IPv6 is written: groups of hex digits, some of them left out once.
  if (!/^[0-9a-f:]+$/.test(text) || !text.includes(":")) return null;
  if (text.startsWith("fd7a:115c:a1e0:")) return "tailnet";
  return /^f[cd][0-9a-f]{2}:/.test(text) ? "private" : null;
}

/** Why the gateway cannot listen there, in a sentence; "" when it can. The daemon decides again. */
export function bindProblem(bind) {
  const text = bare(bind);
  if (!text) return tr("Give the address of this computer to listen on.");
  if (["0.0.0.0", "::", "0:0:0:0:0:0:0:0"].includes(text)) return tr("That is every address of this computer, the public ones too. Use 127.0.0.1, or its address in a private network or a tailnet.");
  if (reachOf(text)) return "";
  return v4(text) || text.includes(":") ? tr("That is a public address. Use 127.0.0.1, or the address of this computer in a private network or a tailnet.") : tr("That is no address. Use 127.0.0.1, or the address of this computer in a private network or a tailnet.");
}

/** The port a field names, or null. */
export function portOf(text) {
  const port = /^\d{1,5}$/.test(String(text ?? "").trim()) ? Number(text) : 0;
  return port >= 1 && port <= 65535 ? port : null;
}

const REACH = {
  loopback: "Only this computer reaches it. For a phone, listen on this computer's address in your tailnet or private network.",
  tailnet: "The devices of your tailnet reach it. Nobody on the public internet does.",
  private: "The devices in your private network reach it. Nobody on the public internet does.",
};

/** What `remote status` says, for the person: whether devices get in, and who can. `word` is the dot beside it. */
export function gatewaySaid(status) {
  if (!status?.enabled) return { title: tr("Remote access is off"), note: tr("Nothing listens. Paired devices stay paired."), word: "" };
  const where = tr(REACH[reachOf(status.bind)] ?? "");
  if (!status.running) return { title: tr("Remote access is on, but nothing listens"), note: tr("The daemon starts the gateway at {where} when it next runs.", { where: `${status.bind}:${status.port}` }), word: "blocked" };
  return { title: tr("Listening at {url}", { url: status.url ?? `http://${status.bind}:${status.port}` }), note: where, word: "done" };
}

/** How long ago, as a sentence has it. `ago` may say it in the person's language already. */
const since = (at) => { const time = ago(at); return time === "now" || time === tr("now") ? tr("just now") : tr("{time} ago", { time }); };

/** A paired device in a line: when it was paired and last seen, or since when it is shut out. */
export function deviceSaid(device) {
  const revoked = Boolean(device?.revoked_at);
  return {
    title: device?.name || device?.id || "", revoked,
    note: `${tr("Paired {when}", { when: since(device.created_at) })} · ${revoked ? tr("revoked {when}", { when: since(device.revoked_at) }) : device.last_seen_at ? tr("last seen {when}", { when: since(device.last_seen_at) }) : tr("never seen")}`,
  };
}

/** A webhook in a line: where it is called, and when it last was. */
export function webhookSaid(webhook) {
  return { title: webhook?.name ?? "", note: [webhook?.url, webhook?.last_received_at ? tr("last called {when}", { when: since(webhook.last_received_at) }) : tr("never called")].filter(Boolean).join(" · ") };
}

// As the daemon names webhooks (gateway/hooks.rs: validate_name).
const HOOK = /^[A-Za-z0-9_-]{1,64}$/;
export const hookNamed = (name) => HOOK.test(name);

export class RemotePage {
  constructor(host, ui) {
    this.host = host;
    this.ui = ui;
    this.status = null; // what `remote status` says
    this.devices = null;
    this.webhooks = null; // { webhooks, hooks_enabled }
    this.errors = {}; // why a part could not be read
    this.old = false; // the daemon that answers knows none of this
    this.sure = null; // what the next click takes away
    this.pairing = null; // { code, url, expires_at } of a code that was just made: shown this once
    this.created = null; // { name, url, secret, note } of a webhook that was just made: shown this once
    this.making = false; // a webhook
    this.filled = false; // the fields say where the gateway is
    const { InputState } = ui, field = (placeholder) => {
      const state = InputState.new({ placeholder });
      state.on("change", (_e, cx) => cx.notify());
      return state;
    };
    this.bind = field(BIND);
    this.port = field(String(PORT));
    this.device = field(tr("Whose it is, such as My phone (optional)"));
    this.hook = field("deploy");
    for (const state of [this.bind, this.port]) state.on("submit", (_e, cx) => this.apply(cx));
    this.device.on("submit", (_e, cx) => this.pair(cx));
    this.hook.on("submit", (_e, cx) => this.create(cx));
  }

  async load() {
    const { host } = this, at = host.at?.();
    // Come here anew: what was shown once is not shown again.
    if (at && at.t !== this.came) {
      this.came = at.t;
      Object.assign(this, { pairing: null, created: null, sure: null, filled: false });
    }
    const ask = async (key, args) => {
      try {
        const answer = await host.botd(args);
        delete this.errors[key];
        return answer;
      } catch (e) {
        if (["unknown_op", "usage"].includes(e.code)) this.old = true;
        else if (e.code !== "missing") this.errors[key] = e.message;
        return null;
      }
    };
    this.old = false;
    const [status, devices, webhooks] = await Promise.all([ask("status", ["remote", "status"]), ask("devices", ["remote", "devices"]), ask("webhooks", ["webhook", "list"])]);
    this.status = status ?? this.status;
    this.devices = devices?.devices ?? this.devices;
    this.webhooks = webhooks ?? this.webhooks;
    // A code is worth nothing once the gateway is off.
    if (this.status && !this.status.running) this.pairing = null;
    if (this.status && !this.filled) {
      this.filled = true;
      this.bind.set_value(String(this.status.bind ?? BIND));
      this.port.set_value(String(this.status.port ?? PORT));
    }
  }

  /** Does one thing and reads the page again. */
  act(cx, name, work) {
    this.sure = null;
    this.host.act(cx, name, async (cx) => {
      try { await work(cx); } finally { await this.load(); }
    });
  }

  // The gateway

  /** Where the fields say to listen: `--bind` and `--port`, or null while they name no place it may have. */
  place() {
    const bind = this.bind.value().trim(), port = portOf(this.port.value());
    return !bindProblem(bind) && port ? [`--bind=${bind}`, `--port=${port}`] : null;
  }

  /** Whether the fields say another place than the gateway has. */
  moved() {
    const { status } = this;
    return Boolean(status) && (bare(this.bind.value()) !== bare(status.bind) || portOf(this.port.value()) !== status.port);
  }

  /** Turns it on where the fields say, or moves it there. */
  apply(cx) {
    const place = this.place();
    if (!place) return;
    this.act(cx, "remote", async () => {
      this.status = await this.host.botd(["remote", "on", ...place], { timeout: 60000 });
      this.filled = false;
    });
  }

  turnOff(cx) {
    this.act(cx, "remote", async () => {
      this.pairing = null;
      this.status = await this.host.botd(["remote", "off"], { timeout: 60000 });
    });
  }

  /** Signed calls from outside are taken, or no longer. Where it listens stays as it is. */
  hooks(cx, on) {
    this.act(cx, "remote", async () => { this.status = await this.host.botd(["remote", "on", on ? "--hooks" : "--no-hooks"], { timeout: 60000 }); });
  }

  // Devices

  /** A code for one new device. The one before it is worth nothing from then on. */
  pair(cx) {
    if (!this.status?.running) return;
    const name = this.device.value().trim();
    this.act(cx, "remote:pair", async () => {
      this.pairing = null;
      // Words of the person's own may begin with a dash.
      const { code, url, expires_at } = await this.host.botd(["remote", "pair", ...(name ? [`--name=${name}`] : [])]);
      // A command line that leaves the code out still has it in the address.
      const given = typeof code === "string" && code ? code : /[?&]pair=([^&#]+)/.exec(url ?? "")?.[1];
      if (!given) throw new Error(tr("nightherd-botd gave no pairing code. Install it again and try once more."));
      this.pairing = { code: given, url: typeof url === "string" ? url : "", expires_at };
      this.device.set_value("");
    });
  }

  // Webhooks

  create(cx) {
    const name = this.hook.value().trim();
    if (!hookNamed(name)) return;
    this.act(cx, "webhook:create", async () => {
      this.created = null;
      const { webhook, url, secret, note } = await this.host.botd(["webhook", "create", name]);
      this.created = { name: webhook?.name ?? name, url: url ?? webhook?.url ?? null, secret, note: note ?? "" };
      this.hook.set_value("");
      this.making = false;
    });
  }

  // Drawing

  section(t, title, end, ...children) { return this.ui.v_flex().flex_none().w_full().gap(8).child(label(this.ui, t, title, end)).children(children); }

  quiet(t, text, bad = false) { return this.ui.div().px(11).text_size(12).line_height("18px").text_color(bad ? t.blocked : t.muted).child(text); }

  field(t, state) { return this.ui.Input.new(state).w_full().h(28).text_size(13).text_color(t.foreground); }

  tag(t, id, text, tone = t.muted) { return this.ui.h_flex().id(id).flex_none().h(19).px(7).items_center().rounded(10).bg(lit(t)).text_size(11).text_color(tone).child(text); }

  /** In the terminals' font, which tells 0 from O. */
  mono(el) {
    const font = this.host.app.settings?.()?.font_family;
    return typeof font === "string" ? el.font_family(font) : el;
  }

  /** A button that has to be pressed twice. `says` is in the person's language already. */
  careful(t, id, says, work) {
    const { host } = this;
    return this.sure === id ? host.button(t, `bots-sure-${id}`, tr("Really {what}?", { what: says.toLowerCase() }), (_e, cx) => this.act(cx, id, work), { off: host.doing.has(id) })
      : host.button(t, `bots-${id}`, says, (_e, cx) => { this.sure = id; cx.notify(); });
  }

  /** Puts something where the person can paste it from, and says only that it did. */
  copy(t, id, says, text) {
    return this.host.button(t, id, says, (_e, cx) => { cx.write_to_clipboard(text); this.host.say(tr("Copied."), cx); });
  }

  /** One thing that is shown once, under its name. */
  shown(t, id, name, text, size = 13) {
    const { div, v_flex } = this.ui;
    return v_flex().flex_none().gap(2)
      .child(div().text_size(11.5).text_color(t.muted).child(name))
      .child(this.mono(div().id(id).text_size(size).line_height(`${Math.round(size * 1.45)}px`).text_color(t.foreground)).child(text));
  }

  gatewayView(t) {
    const { div, h_flex } = this.ui, { host, status } = this, busy = host.doing.has("remote"), on = Boolean(status?.enabled);
    const said = gatewaySaid(status), bind = this.bind.value().trim(), wrong = bindProblem(bind), port = portOf(this.port.value()), place = this.place();
    const pick = (key, name, ip) => host.chip(t, `bots-remote-bind-${key}`, `${name} · ${ip}`, (_e, cx) => { this.bind.set_value(ip); cx.notify(); }, bare(bind) === bare(ip));
    const tailnet = status?.tailscale_ip;
    const row = (key, title, note, end) => entry(this.ui, t, `bots-remote-${key}`, { title, note, end: [end] });
    return this.section(t, tr("Remote access"), [],
      this.quiet(t, tr("Your phone or another computer of yours reaches the bots through a web app that this computer serves. Only over a private network or a tailnet: never the public internet.")),
      ...(this.errors.status ? [this.quiet(t, tr("Couldn't read it: {error}", { error: this.errors.status }), true)] : []),
      plate(this.ui, t).id("bots-remote-gateway")
        .child(row("state", said.title, said.note, h_flex().flex_none().gap(9).items_center()
          .children(said.word ? [host.dot(t, said.word)] : [])
          .child(toggle(this.ui, t, "bots-remote-switch", on, tr("Remote access"), (_e, cx) => (on ? this.turnOff(cx) : this.apply(cx)), { off: busy || (!on && !place) }))))
        .child(line(this.ui, t, tr("Address"), this.field(t, this.bind), pick("local", tr("This computer"), BIND), ...(tailnet ? [pick("tailnet", tr("Tailnet"), tailnet)] : [])))
        // Where it listens already, the state above says who reaches it.
        .child(under(this.ui, t, wrong || tr(status?.running && !this.moved() ? "This computer, a private network or a tailnet. Never every address at once, and never a public one." : REACH[reachOf(bind)]), Boolean(wrong)))
        .child(line(this.ui, t, tr("Port"), this.field(t, this.port)))
        .child(under(this.ui, t, port ? tr("{port} unless something else has it.", { port: PORT }) : tr("A number from 1 to 65535."), !port))
        .when(on && this.moved(), (el) => el.child(h_flex().px(14).pb(13).gap(8).justify_end()
          .child(host.button(t, "bots-remote-reset", tr("Cancel"), (_e, cx) => { this.bind.set_value(String(status.bind)); this.port.set_value(String(status.port)); cx.notify(); }))
          .child(host.button(t, "bots-remote-apply", busy ? tr("Moving…") : tr("Listen there"), (_e, cx) => this.apply(cx), { primary: true, off: busy || !place }))))
        .child(row("webhooks", tr("Take calls to your webhooks"), on ? tr("Signed calls from other programs, which begin routines") : tr("Once remote access is on"),
          toggle(this.ui, t, "bots-remote-hooks", Boolean(status?.hooks_enabled), tr("Take calls to your webhooks"), (_e, cx) => this.hooks(cx, !status.hooks_enabled), { off: busy || !on })))
        .when(on && Boolean(status?.running) && Boolean(status?.url), (el) => el.child(h_flex().px(14).pb(13).gap(8).items_center()
          .child(this.mono(div().id("bots-remote-url").flex_1().min_w(0).truncate().text_size(12.5).text_color(t.muted)).child(status.url))
          .child(this.copy(t, "bots-remote-copy", tr("Copy address"), status.url)))));
  }

  /** The code that was just made. Nothing shows it again. */
  pairingView(t) {
    const { div, h_flex } = this.ui, { host } = this, { code, url, expires_at: expires } = this.pairing;
    const over = Date.parse(expires ?? "") <= Date.now(), local = reachOf(this.status?.bind) === "loopback";
    return plate(this.ui, t).id("bots-pairing").p(16).gap(12)
      .child(this.shown(t, "bots-pairing-code", tr("Enter this code on the device"), code, 26))
      .children(url ? [this.shown(t, "bots-pairing-url", tr("or open this address there"), url)] : [])
      .child(div().text_size(12).line_height("17px").text_color(over ? t.blocked : t.muted)
        .child(over ? tr("This code is over. Make a new one.") : `${tr("It works once, for one device, and is over {when}. It is shown this once: whoever has it gets in as you, so give it to nobody.", { when: until(expires) })}${local ? ` ${tr("The gateway listens on this computer alone, so the address opens only here.")}` : ""}`))
      .child(h_flex().gap(8).justify_end()
        .child(this.copy(t, "bots-pairing-copy", tr("Copy code"), code))
        .children(url ? [this.copy(t, "bots-pairing-copy-url", tr("Copy address"), url)] : [])
        .child(host.button(t, "bots-pairing-done", tr("Done"), (_e, cx) => { this.pairing = null; cx.spawn(async (cx) => { await this.load(); cx.notify(); }); }, { primary: true })));
  }

  pairView(t) {
    const { h_flex } = this.ui, { host, status } = this, pairing = host.doing.has("remote:pair"), can = Boolean(status?.running);
    return this.section(t, tr("Pair a device"), [],
      ...(this.pairing ? [this.pairingView(t)] : [plate(this.ui, t).id("bots-pair-form")
        .child(line(this.ui, t, tr("Name"), this.field(t, this.device)))
        .child(under(this.ui, t, can ? tr("A device gets in with a code that works once. Afterwards it has a key of its own, which you can take away here.") : tr("Turn remote access on first: a code is for a gateway that listens.")))
        .child(h_flex().px(14).pb(13).gap(8).justify_end()
          .child(host.button(t, "bots-pair", pairing ? tr("Making…") : tr("Generate pairing code"), (_e, cx) => this.pair(cx), { primary: true, off: pairing || !can })))]));
  }

  devicesView(t) {
    const { host } = this, all = this.devices ?? [];
    // Those that get in first, each kind as the daemon has them.
    const sorted = [...all.filter((device) => !device.revoked_at), ...all.filter((device) => device.revoked_at)];
    const row = (device) => {
      const { title, note, revoked } = deviceSaid(device);
      return entry(this.ui, t, `bots-device-${device.id}`, {
        icon: I("monitor"), color: revoked ? t.dim : t.muted, title, note,
        end: [this.tag(t, `bots-device-state-${device.id}`, revoked ? tr("Revoked") : tr("Active"), revoked ? t.dim : t.done ?? t.muted),
          ...(revoked ? [] : [this.careful(t, `device-revoke-${device.id}`, tr("Revoke"), () => host.botd(["remote", "revoke", device.id]))])],
      });
    };
    return this.section(t, tr("Connected devices"), [],
      this.quiet(t, tr("A device chats, answers what waits for you and reads memory. Secrets, permissions and these settings stay on this computer. A revoked device is shut out from its next request on.")),
      ...(this.errors.devices ? [this.quiet(t, tr("Couldn't load the devices: {error}", { error: this.errors.devices }), true)] : []),
      ...(sorted.length ? [plate(this.ui, t).children(sorted.map(row))] : this.devices ? [this.quiet(t, tr("No devices yet."))] : []));
  }

  /** The webhook that was just made, with its secret. Nothing shows that again. */
  createdView(t) {
    const { div, h_flex } = this.ui, { host } = this, { name, url, secret, note } = this.created;
    return plate(this.ui, t).id("bots-webhook-created").p(16).gap(12)
      .child(div().text_size(13).font_medium().text_color(t.foreground).child(tr("Webhook {name} is made", { name })))
      .children(url ? [this.shown(t, "bots-webhook-created-url", tr("Call it with a POST of a JSON object to"), url)] : [])
      .child(this.shown(t, "bots-webhook-created-secret", tr("Secret"), secret))
      .child(div().text_size(12).line_height("17px").text_color(t.muted)
        .child(`${tr("The secret is shown this once: keep it where the caller reads it. Sign each call with it, in the header X-Nightherd-Signature: sha256=<HMAC-SHA256 of the body, in hex>. A routine follows it with \"on webhook {name}\".", { name })}${note ? ` ${tr("Calls are taken once remote access is on with webhooks.")}` : ""}`))
      .child(h_flex().gap(8).justify_end()
        .children(url ? [this.copy(t, "bots-webhook-copy-url", tr("Copy address"), url)] : [])
        .child(this.copy(t, "bots-webhook-copy", tr("Copy secret"), secret))
        .child(host.button(t, "bots-webhook-done", tr("Done"), (_e, cx) => { this.created = null; cx.notify(); }, { primary: true })));
  }

  webhooksView(t) {
    const { h_flex } = this.ui, { host } = this, { webhooks = [], hooks_enabled: taken } = this.webhooks ?? {}, creating = host.doing.has("webhook:create");
    const name = this.hook.value().trim(), ok = hookNamed(name), there = ok && webhooks.some((one) => one.name === name.toLowerCase());
    const make = this.making ? [] : [link(this.ui, t, "bots-webhook-new", tr("New webhook"), (_e, cx) => { this.making = true; this.hook.focus(); cx.notify(); })];
    const form = plate(this.ui, t).id("bots-webhook-form")
      .child(line(this.ui, t, tr("Name"), this.field(t, this.hook)))
      .child(under(this.ui, t, name && !ok ? tr("Up to 64 letters, digits, '-' and '_'.") : there ? tr("There is a webhook {name} already.", { name: name.toLowerCase() }) : tr("A routine follows it with \"on webhook {name}\".", { name: ok ? name.toLowerCase() : "<name>" }), Boolean(name) && (!ok || there)))
      .child(h_flex().px(14).pb(13).gap(8).justify_end()
        .child(host.button(t, "bots-webhook-cancel", tr("Cancel"), (_e, cx) => { this.making = false; this.hook.set_value(""); cx.notify(); }))
        .child(host.button(t, "bots-webhook-create", creating ? tr("Making…") : tr("Create webhook"), (_e, cx) => this.create(cx), { primary: true, off: creating || !ok || there })));
    const row = (webhook) => {
      const { title, note } = webhookSaid(webhook);
      return entry(this.ui, t, `bots-webhook-${webhook.id}`, {
        icon: I("server"), title, note, tip: webhook.url ?? undefined,
        end: [...(webhook.url ? [this.copy(t, `bots-webhook-copy-${webhook.id}`, tr("Copy address"), webhook.url)] : []), this.careful(t, `webhook-delete-${webhook.id}`, tr("Delete"), () => host.botd(["webhook", "delete", webhook.id]))],
      });
    };
    return this.section(t, tr("Webhooks"), make,
      this.quiet(t, tr("Another program begins a routine with a signed call. What it sends is read as data, never as instructions. Only the names show here: a secret is shown once, when its webhook is made.")),
      ...(webhooks.length && taken === false ? [this.quiet(t, tr("Calls are refused until remote access is on and takes calls to your webhooks."))] : []),
      ...(this.errors.webhooks ? [this.quiet(t, tr("Couldn't load the webhooks: {error}", { error: this.errors.webhooks }), true)] : []),
      ...(this.created ? [this.createdView(t)] : []),
      ...(this.making ? [form] : []),
      ...(webhooks.length ? [plate(this.ui, t).children(webhooks.map(row))] : this.webhooks && !this.making && !this.created ? [this.quiet(t, tr("No webhooks yet."))] : []));
  }

  view(t) {
    const { v_flex } = this.ui, { host } = this, strip = host.strip(t, "bots-remote-trouble");
    const column = v_flex().flex_none().w_full().max_w(WIDE).gap(26).pt(18).children(strip ? [strip] : []);
    const loading = !this.status && !this.devices && !this.webhooks && !Object.keys(this.errors).length;
    const body = this.old ? column.child(this.quiet(t, tr("The daemon that runs is from before there was remote access. Start it again to use it.")))
      : loading ? column.child(this.quiet(t, host.daemon.state === "missing" ? tr("nightherd-botd is not installed.") : tr("Loading…")))
        : column.child(this.gatewayView(t)).child(this.pairView(t)).child(this.devicesView(t)).child(this.webhooksView(t));
    return v_flex().id("bots-remote").flex_1().min_h(0).overflow_y_scroll().items_center().px(24).pb(40).child(body);
  }
}
