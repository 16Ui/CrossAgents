// CrossAgents Mobile PWA Service Worker:
// 1. Caches the static app shell for instant cold-start on iOS Home Screen.
// 2. Receives free Web Push (VAPID) notifications from the CrossAgents Hub and shows a
//    privacy-safe native iOS lock-screen alert.

// The production build injects the content digest and every required non-WASM asset.
// Install is all-or-nothing. The old worker keeps serving its own shell until activation.
const BUILD = "dev";
const FILES = [];
const PREFIX = "crossagents-mobile-shell-" + self.registration.scope + "-";
const SHELL_CACHE = PREFIX + BUILD;
const urls = new Set(FILES.map(([path]) => new URL(path, self.registration.scope).href));
self.addEventListener("install", event => {
  event.waitUntil(caches.open(SHELL_CACHE).then(cache =>
    cache.addAll(FILES.map(([path, integrity]) =>
      new Request(new URL(path,self.registration.scope), {cache:"reload", integrity})))));
});
self.addEventListener("message", event => {
  if (event.data?.type === "APPLY_UPDATE") event.waitUntil(self.skipWaiting());
});
self.addEventListener("activate", event => {
  event.waitUntil((async () => {
    for (const name of await caches.keys()) {
      if ((name.startsWith(PREFIX) && name !== SHELL_CACHE) || name === "crossagents-mobile-shell-v16")
        await caches.delete(name);
    }
    await self.clients.claim();
  })());
});
self.addEventListener("fetch", event => {
  const req = event.request;
  if (!FILES.length || req.method !== "GET" || !req.url.startsWith(self.registration.scope)) return;
  const entry = new URL("index.html", self.registration.scope).href;
  const url = new URL(req.url);
  url.search = "";
  url.hash = "";
  const navigation = req.mode === "navigate" && [self.registration.scope,entry].includes(url.href);
  if (!navigation && !urls.has(req.url)) return;
  const key = navigation ? entry : req.url;
  event.respondWith(caches.open(SHELL_CACHE).then(async cache => (await cache.match(key)) || fetch(req)));
});

// Every incoming Web Push MUST display a visible notification (iOS revokes subscriptions on silent push).
self.addEventListener("push", (event) => {
  let payload = {
    title: "CrossAgents",
    body: "有一项待你处理的提问或审批",
    tag: "crossagents-notice",
    question_id: "",
    agent_id: "",
  };
  if (event.data) {
    try {
      const parsed = event.data.json();
      payload = { ...payload, ...parsed };
    } catch {
      const text = event.data.text();
      if (text) payload.body = text;
    }
  }

  event.waitUntil(
    self.registration.showNotification(payload.title || "CrossAgents", {
      body: payload.body || "有一项待你处理的提问或审批",
      icon: "./icon-192.png",
      badge: "./icon-192.png",
      tag: payload.tag || "crossagents-notice",
      renotify: false,
      data: {
        category: payload.category,
        question_id: payload.question_id || "",
        agent_id: payload.agent_id || "",
      },
    }),
  );
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const data = event.notification.data || {};
  const targetHash = data.question_id ? `#inbox?q=${encodeURIComponent(data.question_id)}` : data.agent_id
    ? `#session?id=${encodeURIComponent(data.agent_id)}`
    : data.category === "quota" ? "#status" : "#inbox";

  event.waitUntil(
    self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((clients) => {
      for (const client of clients) {
        if ("focus" in client && client.url.startsWith(self.registration.scope)) {
          client.postMessage({
            type: "OPEN_NOTICE", targetHash,
            question_id: data.question_id || "",
            agent_id: data.agent_id || "",
          });
          return client.focus();
        }
      }
      if (self.clients.openWindow) {
        return self.clients.openWindow(`./${targetHash}`);
      }
      return undefined;
    }),
  );
});
