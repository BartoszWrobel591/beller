const SHELL_CACHE = "app-shell";
const SHELL_FILES = ["/", "/app.js", "/manifest.webmanifest", "/icon-180.png"];
const LAST_FILE_THE_PAGE_LOADS = "/app.js";

async function saveShell() {
  const cache = await caches.open(SHELL_CACHE);
  await cache.addAll(SHELL_FILES);
}

self.addEventListener("install", (event) => event.waitUntil(saveShell().then(() => self.skipWaiting())));

self.addEventListener("activate", (event) => event.waitUntil(self.clients.claim()));

async function savedElseFromNetwork(request) {
  const saved = await caches.match(new URL(request.url).pathname);
  return saved ?? fetch(request);
}

self.addEventListener("fetch", (event) => {
  const url = new URL(event.request.url);
  const isPageFile = url.origin === location.origin && !url.pathname.startsWith("/api/");
  if (event.request.method !== "GET" || !isPageFile) return;
  const answer = savedElseFromNetwork(event.request);
  event.respondWith(answer);
  if (url.pathname === LAST_FILE_THE_PAGE_LOADS) event.waitUntil(answer.then(saveShell).catch(() => {}));
});

async function closeReadAlerts({ unread, lastId }) {
  for (const shown of await self.registration.getNotifications()) {
    const wasKnownToTheList = Number(shown.tag) <= lastId;
    if (wasKnownToTheList && !unread.includes(shown.tag)) shown.close();
  }
}

self.addEventListener("push", (event) => event.waitUntil(closeReadAlerts(event.notification.data)));
