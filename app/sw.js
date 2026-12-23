const SHELL_CACHE = "app-shell";
const SHELL_FILES = ["/", "/app.js", "/manifest.webmanifest", "/icon-180.png"];
const NETWORK_WAIT_MS = 4000;

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches
      .open(SHELL_CACHE)
      .then((cache) => cache.addAll(SHELL_FILES))
      .then(() => self.skipWaiting()),
  );
});

self.addEventListener("activate", (event) => event.waitUntil(self.clients.claim()));

async function fromNetworkElseSaved(request) {
  const path = new URL(request.url).pathname;
  let response;
  let failure;
  try {
    response = await fetch(request, { signal: AbortSignal.timeout(NETWORK_WAIT_MS) });
    if (response.ok && SHELL_FILES.includes(path)) {
      const copy = response.clone();
      await caches.open(SHELL_CACHE).then((cache) => cache.put(path, copy));
    }
    if (response.ok) return response;
  } catch (error) {
    failure = error;
  }
  const saved = await caches.match(path);
  if (saved) return saved;
  if (failure) throw failure;
  return response;
}

self.addEventListener("fetch", (event) => {
  const url = new URL(event.request.url);
  const isPageFile = url.origin === location.origin && !url.pathname.startsWith("/api/");
  if (event.request.method === "GET" && isPageFile) {
    event.respondWith(fromNetworkElseSaved(event.request));
  }
});

async function closeReadAlerts({ unread, lastId }) {
  for (const shown of await self.registration.getNotifications()) {
    const wasKnownToTheList = Number(shown.tag) <= lastId;
    if (wasKnownToTheList && !unread.includes(shown.tag)) shown.close();
  }
}

self.addEventListener("push", (event) => event.waitUntil(closeReadAlerts(event.notification.data)));
