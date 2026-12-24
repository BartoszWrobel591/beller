const REFRESH_EVERY_MS = 10_000;
const ANSWER_WAIT_MS = 8_000;
const TEST_ANSWER_WAIT_MS = 60_000;
const BRIEF_MESSAGE_MS = 8_000;
const RENEWAL_WAIT_MS = 10_000;
const DAY_MS = 86_400_000;

const byId = (id) => document.getElementById(id);

const openedFromHomeScreen =
  navigator.standalone === true || matchMedia("(display-mode: standalone)").matches;
const iphoneShowsAlertsByItself = "pushManager" in window;
const onAppleMobile = "standalone" in navigator;

function showOnly(group, name) {
  for (const part of document.querySelectorAll(`[data-${group}]`)) part.hidden = part.dataset[group] !== name;
}

let endOfBriefMessage;

function say(text, isProblem = false) {
  clearTimeout(endOfBriefMessage);
  byId("status").textContent = text;
  byId("status").classList.toggle("problem", isProblem);
}

function sayBriefly(text) {
  say(text);
  endOfBriefMessage = setTimeout(say, BRIEF_MESSAGE_MS, "");
}

class NoAnswer extends Error {}

const NOT_MODIFIED = 304;
const TAILSCALE_FOUND_NO_NOTIFIER = [502, 503, 504];

const latestAnswers = new Map();

async function callApi(path, body, waitMs = ANSWER_WAIT_MS) {
  const latest = body ? undefined : latestAnswers.get(path);
  let response;
  let answer;
  try {
    response = await fetch(path, {
      method: body ? "POST" : "GET",
      headers: { ...(body && { "Content-Type": "application/json" }), ...(latest && { "If-None-Match": latest.tag }) },
      body: body && JSON.stringify(body),
      signal: AbortSignal.timeout(waitMs),
    });
    if (latest && response.status === NOT_MODIFIED) return latest.answer;
    answer = response.ok ? await response.json() : await response.json().catch(() => ({}));
  } catch {
    throw new NoAnswer("Can't reach your PC. Check that it's on and Tailscale is connected.");
  }
  if (TAILSCALE_FOUND_NO_NOTIFIER.includes(response.status)) {
    throw new NoAnswer("Your PC is on, but Beller isn't answering. Check that it's running.");
  }
  if (!response.ok) throw new Error(answer.error ?? `Your PC answered with error ${response.status}.`);
  const tag = response.headers.get("ETag");
  if (tag) latestAnswers.set(path, { tag, answer });
  return answer;
}

function oneAtATime(action) {
  let running;
  return () => {
    running ??= action().finally(() => {
      running = undefined;
    });
    return running;
  };
}

function onTap(id, action) {
  const button = byId(id);
  button.addEventListener("click", async () => {
    button.disabled = true;
    say("");
    try {
      await action();
    } catch (error) {
      say(error.message, true);
    } finally {
      button.disabled = false;
    }
  });
}

const relativeTime = new Intl.RelativeTimeFormat(undefined, { numeric: "auto", style: "narrow" });

function timeAgo(epochMillis) {
  const minutes = Math.round((epochMillis - Date.now()) / 60_000);
  if (Math.abs(minutes) < 60) return relativeTime.format(minutes, "minute");
  const hours = Math.round(minutes / 60);
  if (Math.abs(hours) < 24) return relativeTime.format(hours, "hour");
  return relativeTime.format(Math.round(hours / 24), "day");
}

const clockTime = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
const fullDay = new Intl.DateTimeFormat(undefined, { weekday: "long", day: "numeric", month: "long" });

function dayName(epochMillis) {
  const daysAgo = Math.round((new Date().setHours(0, 0, 0, 0) - new Date(epochMillis).setHours(0, 0, 0, 0)) / DAY_MS);
  return daysAgo < 2 ? relativeTime.format(-daysAgo, "day") : fullDay.format(epochMillis);
}

function alertItem({ title, body, link }, when) {
  const item = byId("alert-template").content.firstElementChild.cloneNode(true);
  const [thread, ...details] = body.split("\n");
  item.querySelector(".title").textContent = title;
  item.querySelector(".when").textContent = when;
  item.querySelector("strong").textContent = thread;
  item.querySelector(".details").textContent = details.join(" ");
  if (link) item.querySelector("a").href = link;
  return item;
}

function historyOfOneDay(day, alerts) {
  const heading = document.createElement("h2");
  heading.textContent = day;
  const list = document.createElement("ul");
  list.append(...alerts.map((alert) => alertItem(alert, clockTime.format(alert.happenedAt))));
  return [heading, list];
}

let shownAlertsAndMinute;

function showAlerts(alerts) {
  const alertsAndMinute = JSON.stringify([alerts, Math.floor(Date.now() / 60_000)]);
  if (alertsAndMinute === shownAlertsAndMinute) return;
  shownAlertsAndMinute = alertsAndMinute;

  const unread = alerts.filter((alert) => alert.unread);
  const readByDay = Map.groupBy(alerts.filter((alert) => !alert.unread), (alert) => dayName(alert.happenedAt));
  byId("unread-count").textContent = unread.length === 0 ? "Nothing unread" : `${unread.length} unread`;
  byId("unread").replaceChildren(...unread.map((alert) => alertItem(alert, timeAgo(alert.happenedAt))));
  byId("history").replaceChildren(...[...readByDay].flatMap(([day, read]) => historyOfOneDay(day, read)));
  byId("no-alerts").hidden = alerts.length > 0;
  byId("alerts").hidden = false;
}

async function matchPhoneTo({ alerts, lastId }) {
  const unread = alerts.filter((alert) => alert.unread);
  const registration = await navigator.serviceWorker.ready;
  const unreadTags = unread.map((alert) => String(alert.id));
  for (const shown of await registration.getNotifications()) {
    const wasKnownToThePc = Number(shown.tag) <= lastId;
    if (wasKnownToThePc && !unreadTags.includes(shown.tag)) shown.close();
  }
  if (!("setAppBadge" in navigator)) return;
  if (unread.length > 0) await navigator.setAppBadge(unread.length);
  else await navigator.clearAppBadge();
}

const refresh = oneAtATime(async () => {
  let problem;
  try {
    const answer = await callApi("/api/alerts");
    problem = answer.problem;
    showAlerts(answer.alerts);
    matchPhoneTo(answer).catch(() => {});
  } catch (error) {
    problem = error.message;
  }
  byId("problem").textContent = problem ?? "";
});

function refreshIfVisible() {
  if (document.visibilityState === "visible") refresh();
}

let endOfRenewal;

function renewThrough(worker) {
  endOfRenewal = new Promise((resolve) => {
    navigator.serviceWorker.addEventListener("message", resolve, { once: true });
    setTimeout(resolve, RENEWAL_WAIT_MS);
  });
  worker.postMessage("renew");
}

async function shareWithPc(registration, subscription) {
  const { endpoint, keys } = subscription.toJSON();
  const replaces = await (await caches.match("/replaced-address"))?.text();
  const phone = { replaces, endpoint, ...keys, appUrl: `${location.origin}/` };
  const { mustRenew } = await callApi(replaces ? "/api/renew" : "/api/subscribe", phone);
  if (replaces) await caches.delete("unfinished-renewal");
  for (const warning of await registration.getNotifications({ tag: "renewal" })) warning.close();
  if (mustRenew) renewThrough(registration.active);
}

function describeTest({ phones, accepted, problems }) {
  if (phones === 0) throw new Error("Your PC has no phone saved. Close and reopen this app.");
  if (accepted === 0) throw new Error(`Apple refused the alert: ${problems.join(", ")}`);
  return "Sent. It should appear in a few seconds.";
}

async function showAlertsStateOf(registration) {
  if (Notification.permission === "denied") return showOnly("alerts", "blocked");
  const subscription = await registration.pushManager.getSubscription();
  showOnly("alerts", subscription ? "on" : "off");
  return subscription;
}

const checkSubscription = oneAtATime(async () => {
  const registration = await navigator.serviceWorker.ready;
  const subscription = await showAlertsStateOf(registration);
  if (!subscription) return;
  await shareWithPc(registration, subscription).catch((error) => {
    if (!(error instanceof NoAnswer)) say(error.message, true);
  });
});

function catchUpIfVisible() {
  if (document.visibilityState !== "visible") return;
  refresh();
  checkSubscription();
}

function listenToButtons(registration) {
  const menu = byId("menu");
  menu.addEventListener("click", () => menu.hidePopover());

  onTap("turn-on", async () => {
    const { publicKey } = await callApi("/api/key");
    let subscription;
    try {
      subscription = await registration.pushManager.subscribe({
        userVisibleOnly: true,
        applicationServerKey: publicKey,
      });
    } catch (error) {
      if (Notification.permission === "denied") return showOnly("alerts", "blocked");
      throw new Error(`Couldn't turn on alerts: ${error.message}`);
    }
    await shareWithPc(registration, subscription);
    showOnly("alerts", "on");
  });

  onTap("test", async () => {
    say("Sending a test alert…");
    await endOfRenewal;
    sayBriefly(describeTest(await callApi("/api/test", {}, TEST_ANSWER_WAIT_MS)));
  });

  onTap("turn-off", async () => {
    const subscription = await registration.pushManager.getSubscription();
    if (subscription) {
      await subscription.unsubscribe();
      await callApi("/api/unsubscribe", { endpoint: subscription.endpoint }).catch(() => {});
    }
    showOnly("alerts", "off");
  });
}

async function start() {
  if (!openedFromHomeScreen && onAppleMobile) return showOnly("view", "install");
  if (!iphoneShowsAlertsByItself) return showOnly("view", "unsupported");
  showOnly("view", "app");

  setInterval(refreshIfVisible, REFRESH_EVERY_MS);
  document.addEventListener("visibilitychange", catchUpIfVisible);
  refresh();

  await navigator.serviceWorker.register("/sw.js");
  const registration = await navigator.serviceWorker.ready;
  listenToButtons(registration);
  navigator.serviceWorker.addEventListener("message", () => showAlertsStateOf(registration));
  await checkSubscription();
}

start().catch((error) => say(error.message, true));
