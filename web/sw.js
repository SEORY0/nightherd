// The service worker of the Nightherd web app. It keeps the shell (the
// page, its script, its style, its icon) so that the app opens at once and
// while the desktop cannot be reached. It never keeps or answers anything
// a device asked for: /api/, /blob/, /events and /hooks/ always go to the
// network, untouched.

const CACHE = "nightherd-shell-v2";
const SHELL = ["/", "/app.js", "/app.css", "/icon.svg", "/manifest.webmanifest"];
const NEVER = ["/api/", "/blob/", "/events", "/hooks/"];

self.addEventListener("install", (event) => {
  event.waitUntil(caches.open(CACHE).then((cache) => cache.addAll(SHELL)).then(() => self.skipWaiting()));
});

self.addEventListener("activate", (event) => {
  const old = (names) => Promise.all(names.filter((name) => name !== CACHE).map((name) => caches.delete(name)));
  event.waitUntil(caches.keys().then(old).then(() => self.clients.claim()));
});

self.addEventListener("fetch", (event) => {
  const request = event.request;
  const url = new URL(request.url);
  if (request.method !== "GET" || url.origin !== self.location.origin) return;
  if (NEVER.some((path) => url.pathname.startsWith(path))) return;
  const path = url.pathname === "/index.html" ? "/" : url.pathname;
  if (!SHELL.includes(path)) return;
  // The network first, so that a new build is seen at once; the copy that
  // was kept only when the desktop does not answer.
  event.respondWith(
    fetch(request)
      .then((response) => {
        if (response.ok) {
          const copy = response.clone();
          caches.open(CACHE).then((cache) => cache.put(path, copy));
        }
        return response;
      })
      .catch(() => caches.match(path).then((kept) => kept || Response.error())),
  );
});

// A push says who waits and never what was said: the app reads the rest
// from the desktop itself once it is opened.
self.addEventListener("push", (event) => {
  let told = {};
  try {
    told = event.data ? event.data.json() : {};
  } catch (_) {
    told = {};
  }
  const title = typeof told.title === "string" ? told.title : "Nightherd";
  // Without words from the desktop: a line in the browser's language. The choice made in the app is not known here.
  const korean = Boolean(self.navigator && typeof self.navigator.language === "string" && self.navigator.language.toLowerCase().startsWith("ko"));
  const body = typeof told.body === "string" ? told.body : korean ? "봇이 기다리고 있어요" : "A bot is waiting for you";
  const tag = typeof told.kind === "string" ? told.kind : "waiting";
  event.waitUntil(self.registration.showNotification(title, { body, tag, icon: "/icon.svg", badge: "/icon.svg" }));
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const open = self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((windows) => {
    const one = windows.find((client) => "focus" in client);
    return one ? one.focus() : self.clients.openWindow("/");
  });
  event.waitUntil(open);
});
