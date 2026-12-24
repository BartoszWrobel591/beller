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

async function closeAlerts(tags) {
  for (const tag of tags) {
    for (const shown of await self.registration.getNotifications({ tag })) shown.close();
  }
}

async function closeReadAlerts({ unread, lastId }) {
  const shown = await self.registration.getNotifications();
  const isRead = (tag) => Number(tag) <= lastId && !unread.includes(tag);
  await closeAlerts(shown.map(({ tag }) => tag).filter(isRead));
}

const PC_ANSWER_WAIT_MS = 4_000;
const RETRY_PAUSES_MS = [300, 1_000];
const RENEWAL_TIME_MS = 8_000;

const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function persistently(action) {
  for (const pauseMs of RETRY_PAUSES_MS) {
    try {
      return await action();
    } catch {
      await pause(pauseMs);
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

async function replaceSubscription(replaced, applicationServerKey) {
  const unfinishedRenewal = await caches.open("unfinished-renewal");
  await unfinishedRenewal.put("/replaced-address", new Response(replaced.endpoint));
  await replaced.unsubscribe();
  const subscription = await persistently(() =>
    self.registration.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey }),
  );
  const { endpoint, keys } = subscription.toJSON();
  const phone = { replaces: replaced.endpoint, endpoint, ...keys, appUrl: `${location.origin}/` };
  await persistently(() => callPc("/api/renew", phone));
  await caches.delete("unfinished-renewal");
}

function askToOpenTheApp() {
  return self.registration.showNotification("⚠️ Open Beller to keep getting alerts", {
    body: "Your phone couldn't renew its connection to your PC.",
    navigate: `${location.origin}/`,
    tag: "renewal",
  });
}

async function renewIfThePcAnswers() {
  const outOfTime = pause(RENEWAL_TIME_MS);
  const { publicKey } = await callPc("/api/key");
  const subscription = await self.registration.pushManager.getSubscription();
  if (!subscription) return;
  const replacement = replaceSubscription(subscription, publicKey);
  const isReplaced = await Promise.race([replacement.then(() => true, () => false), outOfTime]);
  if (!isReplaced) await askToOpenTheApp();
}

async function tellTheApp(message) {
  for (const page of await self.clients.matchAll()) page.postMessage(message);
}

let renewal;

function renew() {
  renewal ??= renewIfThePcAnswers().finally(() => {
    renewal = undefined;
    return tellTheApp("renewal ended");
  });
  return renewal;
}

async function obeyHiddenPush({ close, unreadCount }) {
  await Promise.allSettled([closeAlerts(close), navigator.setAppBadge?.(unreadCount)]);
  await renew();
}

self.addEventListener("push", (event) => {
  const alert = event.notification;
  event.waitUntil(alert ? closeReadAlerts(alert.data) : obeyHiddenPush(event.data.json()));
});

self.addEventListener("message", (event) => {
  if (event.data === "renew") event.waitUntil(renew());
});
