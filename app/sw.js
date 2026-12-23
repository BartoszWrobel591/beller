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

async function closeAlerts(tags) {
  for (const tag of tags) {
    for (const shown of await self.registration.getNotifications({ tag })) shown.close();
  }
}

async function showOnBadge(unreadCount) {
  await navigator.setAppBadge(unreadCount);
}

const PC_ANSWER_WAIT_MS = 4_000;
const RETRY_PAUSES_MS = [300, 1_000];

async function persistently(action) {
  for (const pauseMs of RETRY_PAUSES_MS) {
    try {
      return await action();
    } catch {
      await new Promise((resolve) => setTimeout(resolve, pauseMs));
    }
  }
  return action();
}

async function callPc(path, body) {
  const response = await fetch(path, {
    method: body ? "POST" : "GET",
    headers: body && { "Content-Type": "application/json" },
    body: body && JSON.stringify(body),
    signal: AbortSignal.timeout(PC_ANSWER_WAIT_MS),
  });
  if (!response.ok) throw new Error(`Your PC answered with error ${response.status}.`);
  return response.json();
}

async function subscribeAgain(replaced, applicationServerKey) {
  const subscription = await persistently(() =>
    self.registration.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey }),
  );
  const { endpoint, keys } = subscription.toJSON();
  const renewal = {
    replaces: replaced.endpoint,
    endpoint,
    p256dh: keys.p256dh,
    auth: keys.auth,
    appUrl: `${location.origin}/`,
  };
  await persistently(() => callPc("/api/renew", renewal));
}

function askToOpenTheApp() {
  return self.registration.showNotification("⚠️ Open Beller to keep getting alerts", {
    body: "Your phone couldn't renew its connection to your PC.",
    navigate: `${location.origin}/`,
    tag: "renewal",
  });
}

async function renewWhileThePcAnswers() {
  const { publicKey } = await callPc("/api/key");
  const subscription = await self.registration.pushManager.getSubscription();
  if (!subscription) return;
  await subscription.unsubscribe();
  await subscribeAgain(subscription, publicKey).catch(askToOpenTheApp);
}

let renewal;

function renew() {
  renewal ??= renewWhileThePcAnswers().finally(() => {
    renewal = undefined;
  });
  return renewal;
}

async function obeyHiddenPush({ close, unreadCount }) {
  await Promise.allSettled([closeAlerts(close), showOnBadge(unreadCount)]);
  await renew();
}

self.addEventListener("push", (event) => {
  const alert = event.notification;
  event.waitUntil(alert ? closeReadAlerts(alert.data) : obeyHiddenPush(event.data.json()));
});

self.addEventListener("message", (event) => {
  if (event.data !== "renew") return;
  event.waitUntil(renew().finally(() => event.source.postMessage("renewal ended")));
});
