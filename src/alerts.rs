use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use jiff::{SignedDuration, Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};

use crate::config::QuietHours;
use crate::engine::{Notice, Thread, alert_text};
use crate::phones::Phones;
use crate::push::{ApplePush, Push, PushError, UnreadList};
use crate::saved::Saved;

const UNDELIVERED_ALERT_MAX_AGE: SignedDuration = SignedDuration::from_hours(6);
const SHORTEST_RETRY: SignedDuration = SignedDuration::from_secs(10);
const ALERT_ABOUT_THE_NOTIFIER: &str = "notifier";
const HISTORY_MAX_ALERTS: usize = 200;

pub type Endpoint = String;

pub trait PushService {
    fn phones(&self) -> Vec<Endpoint>;
    fn send(&self, phone: &Endpoint, push: &Push, now: Timestamp) -> Result<(), PushError>;
    fn forget(&self, phone: &Endpoint);
}

#[derive(Clone)]
pub struct ToPhones {
    pub phones: Arc<Phones>,
    pub apple: Arc<ApplePush>,
    pub quiet_hours: Option<QuietHours>,
}

impl ToPhones {
    pub fn new(phones: Phones, quiet_hours: Option<QuietHours>) -> anyhow::Result<Self> {
        Ok(Self {
            apple: Arc::new(ApplePush::new(phones.keys())?),
            phones: Arc::new(phones),
            quiet_hours,
        })
    }
}

impl PushService for ToPhones {
    fn phones(&self) -> Vec<Endpoint> {
        let phones = self.phones.all();
        let endpoint = |phone: crate::phones::Phone| phone.endpoint().as_str().to_owned();
        phones.into_iter().map(endpoint).collect()
    }

    fn send(&self, phone: &Endpoint, push: &Push, now: Timestamp) -> Result<(), PushError> {
        let phone = self
            .phones
            .with_endpoint(phone)
            .ok_or(PushError::PhoneGone)?;
        let local_time = ZonedDateTime::now().time();
        let quiet = self
            .quiet_hours
            .is_some_and(|quiet_hours| quiet_hours.include(local_time));
        self.apple.send(&phone, push, quiet, now)
    }

    fn forget(&self, phone: &Endpoint) {
        if let Err(error) = self.phones.remove(phone) {
            eprintln!("cannot forget a phone: {error:#}");
        }
    }
}

#[derive(Serialize)]
pub struct TestOutcome {
    phones: usize,
    accepted: usize,
    problems: Vec<String>,
}

impl TestOutcome {
    pub fn summary(&self) -> String {
        let problems = self.problems.join("; ");
        match (self.phones, self.accepted) {
            (0, _) => "no phone takes alerts yet".to_owned(),
            (phones, accepted) if accepted == phones => {
                format!("Apple accepted it for {phones} of {phones} phones")
            }
            (phones, accepted) => {
                format!("Apple accepted it for {accepted} of {phones} phones: {problems}")
            }
        }
    }
}

pub fn send_test_alert(service: &impl PushService, now: Timestamp) -> TestOutcome {
    let test = Push {
        title: "🔔 Test".into(),
        body: "Your PC can send alerts to this phone.".into(),
        tag: "test".into(),
        replaces_undelivered: "test".into(),
        thread_link: None,
        unread: None,
    };
    let phones = service.phones();
    let mut problems = Vec::new();
    for phone in &phones {
        match service.send(phone, &test, now) {
            Ok(()) => {}
            Err(PushError::PhoneGone) => {
                service.forget(phone);
                problems.push("a phone no longer takes alerts, so it is forgotten".to_owned());
            }
            Err(PushError::Refused(reason) | PushError::RetryLater { reason, .. }) => {
                problems.push(reason);
            }
        }
    }
    TestOutcome {
        phones: phones.len(),
        accepted: phones.len() - problems.len(),
        problems,
    }
}

pub struct Terminal;

impl PushService for Terminal {
    fn phones(&self) -> Vec<Endpoint> {
        vec!["terminal".to_owned()]
    }

    fn send(&self, _phone: &Endpoint, push: &Push, _now: Timestamp) -> Result<(), PushError> {
        let link = push
            .thread_link
            .as_ref()
            .map_or(String::new(), |link| format!("\n[opens] {link}"));
        let unread = push.unread.as_ref().map_or(String::new(), |unread| {
            format!("\n[unread] {}", unread.tags().join(", "))
        });
        println!(
            "--- would send alert {} ---\n{}\n{}{link}{unread}\n",
            push.tag, push.title, push.body
        );
        Ok(())
    }

    fn forget(&self, _phone: &Endpoint) {}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Alert {
    id: u64,
    thread_id: Option<String>,
    title: String,
    body: String,
    link: Option<String>,
    #[serde(with = "jiff::fmt::serde::timestamp::millisecond::required")]
    happened_at: Timestamp,
    unread: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    last_id: u64,
    alerts: Vec<Alert>,
}

impl Record {
    pub fn last_id(&self) -> u64 {
        self.last_id
    }

    pub fn newest_first(&self) -> impl Iterator<Item = &Alert> {
        self.alerts.iter().rev()
    }

    fn unread_list(&self) -> UnreadList {
        let unread = self.alerts.iter().filter(|alert| alert.unread);
        UnreadList {
            ids: unread.map(|alert| alert.id).collect(),
            last_id: self.last_id,
        }
    }

    fn add_about_a_thread(&mut self, notice: &Notice, thread: &Thread) {
        self.mark_as_read(|earlier| earlier.thread_id.as_ref() == Some(&thread.thread_id));
        let (title, body) = alert_text(notice, thread);
        self.add(|id| Alert {
            id,
            thread_id: Some(thread.thread_id.clone()),
            title,
            body,
            link: thread.link.clone(),
            happened_at: notice.happened_at,
            unread: true,
        })
    }

    fn add_about_the_notifier(&mut self, title: String, body: String, now: Timestamp) {
        self.add(|id| Alert {
            id,
            thread_id: None,
            title,
            body,
            link: None,
            happened_at: now,
            unread: false,
        })
    }

    fn add(&mut self, alert: impl FnOnce(u64) -> Alert) {
        self.last_id += 1;
        self.alerts.push(alert(self.last_id));
        while self.alerts.len() > HISTORY_MAX_ALERTS
            && let Some(oldest_read) = self.alerts.iter().position(|alert| !alert.unread)
        {
            self.alerts.remove(oldest_read);
        }
    }

    fn mark_as_read(&mut self, was_read: impl Fn(&Alert) -> bool) {
        for alert in &mut self.alerts {
            alert.unread &= !was_read(alert);
        }
    }

    fn push_for(&self, id: u64) -> Option<Push> {
        let alert = self.alerts.iter().find(|alert| alert.id == id)?;
        let (tag, replaces_undelivered) = match &alert.thread_id {
            Some(_) if !alert.unread => return None,
            Some(thread_id) => (alert.id.to_string(), thread_id.as_str()),
            None => (
                ALERT_ABOUT_THE_NOTIFIER.to_owned(),
                ALERT_ABOUT_THE_NOTIFIER,
            ),
        };
        Some(Push {
            title: alert.title.clone(),
            body: alert.body.clone(),
            tag,
            replaces_undelivered: replaces_undelivered.to_owned(),
            thread_link: alert.link.clone(),
            unread: Some(self.unread_list()),
        })
    }
}

struct Delivery {
    phone: Endpoint,
    alert_id: u64,
    queued_at: Timestamp,
}

struct Queue {
    record: Saved<Record>,
    outbox: VecDeque<Delivery>,
    retry_at: Option<Timestamp>,
}

impl Queue {
    fn change_record(&mut self, change: impl FnOnce(&mut Record)) {
        if let Err(error) = self.record.change(change) {
            eprintln!("cannot remember the alerts: {error:#}");
        }
    }

    fn time_to_next_delivery(&self, now: Timestamp) -> Option<Duration> {
        self.outbox.front()?;
        let time_to_retry = self.retry_at.map(|retry_at| retry_at.duration_since(now));
        let time_to_retry = time_to_retry.and_then(|time| Duration::try_from(time).ok());
        Some(time_to_retry.unwrap_or_default())
    }

    fn take_next_delivery(&mut self, now: Timestamp) -> Option<(Delivery, Push)> {
        if self.time_to_next_delivery(now)? > Duration::ZERO {
            return None;
        }
        while let Some(delivery) = self.outbox.pop_front() {
            if now.duration_since(delivery.queued_at) > UNDELIVERED_ALERT_MAX_AGE {
                eprintln!("dropped an undelivered alert: too old to be useful");
                continue;
            }
            if let Some(push) = self.record.push_for(delivery.alert_id) {
                return Some((delivery, push));
            }
        }
        None
    }
}

pub struct Alerts<Service: PushService> {
    service: Service,
    queue: Mutex<Queue>,
    alert_was_queued: Condvar,
}

impl<Service: PushService> Alerts<Service> {
    pub fn new(service: Service, record: Saved<Record>) -> Self {
        Self {
            service,
            queue: Mutex::new(Queue {
                record,
                outbox: VecDeque::new(),
                retry_at: None,
            }),
            alert_was_queued: Condvar::new(),
        }
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn record(&self) -> Record {
        Record::clone(&self.queue().record)
    }

    pub fn queue_notice(&self, notice: &Notice, thread: &Thread, now: Timestamp) {
        self.queue_for_every_phone(now, |record| record.add_about_a_thread(notice, thread));
    }

    pub fn queue_alert_about_the_notifier(&self, title: String, body: String, now: Timestamp) {
        self.queue_for_every_phone(now, |record| {
            record.add_about_the_notifier(title, body, now)
        });
    }

    pub fn mark_seen_threads_as_read(&self, threads: &[Thread]) {
        let still_unread = |alert: &Alert| {
            threads.iter().any(|thread| {
                alert.thread_id.as_ref() == Some(&thread.thread_id)
                    && !thread.was_seen_since(alert.happened_at)
            })
        };
        self.queue()
            .change_record(|record| record.mark_as_read(|alert| !still_unread(alert)));
    }

    fn queue_for_every_phone(&self, now: Timestamp, add_alert: impl FnOnce(&mut Record)) {
        let phones = self.service.phones();
        if phones.is_empty() {
            eprintln!("no phone takes alerts yet: open the app on your iPhone to turn them on");
        }
        let mut queue = self.queue();
        queue.change_record(add_alert);
        let alert_id = queue.record.last_id;
        queue
            .outbox
            .extend(phones.into_iter().map(|phone| Delivery {
                phone,
                alert_id,
                queued_at: now,
            }));
        self.alert_was_queued.notify_one();
    }

    pub fn keep_delivering(&self) -> ! {
        loop {
            self.wait_until_a_delivery_is_due();
            self.deliver(Timestamp::now);
        }
    }

    fn wait_until_a_delivery_is_due(&self) {
        let mut queue = self.queue();
        loop {
            queue = match queue.time_to_next_delivery(Timestamp::now()) {
                Some(Duration::ZERO) => return,
                Some(time) => {
                    let woken = self.alert_was_queued.wait_timeout(queue, time);
                    woken.unwrap_or_else(PoisonError::into_inner).0
                }
                None => {
                    let woken = self.alert_was_queued.wait(queue);
                    woken.unwrap_or_else(PoisonError::into_inner)
                }
            };
        }
    }

    fn deliver(&self, clock: impl Fn() -> Timestamp) {
        loop {
            let now = clock();
            let Some((delivery, push)) = self.queue().take_next_delivery(now) else {
                return;
            };
            match self.service.send(&delivery.phone, &push, now) {
                Ok(()) => {}
                Err(PushError::Refused(reason)) => {
                    eprintln!("could not send an alert: {reason}");
                }
                Err(PushError::PhoneGone) => {
                    eprintln!("a phone no longer takes alerts, so it is forgotten");
                    self.service.forget(&delivery.phone);
                    let is_for_another_phone = |queued: &Delivery| queued.phone != delivery.phone;
                    self.queue().outbox.retain(is_for_another_phone);
                }
                Err(PushError::RetryLater { after, reason }) => {
                    let after = after.max(SHORTEST_RETRY);
                    eprintln!("{reason}; trying again in {}s", after.as_secs());
                    let mut queue = self.queue();
                    queue.retry_at = Some(clock() + after);
                    queue.outbox.push_front(delivery);
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::thread;

    use super::*;
    use crate::engine::Kind;

    #[derive(Default)]
    struct TwoPhones {
        sent: RefCell<Vec<String>>,
        apple_is_unreachable: RefCell<bool>,
    }

    impl PushService for TwoPhones {
        fn phones(&self) -> Vec<Endpoint> {
            vec!["iphone".into(), "ipad".into()]
        }

        fn send(&self, phone: &Endpoint, push: &Push, _now: Timestamp) -> Result<(), PushError> {
            if *self.apple_is_unreachable.borrow() {
                return Err(PushError::RetryLater {
                    after: SignedDuration::from_secs(30),
                    reason: "busy".into(),
                });
            }
            let unread = push.unread.as_ref().unwrap().tags().join(",");
            let sent = format!("{} to {phone}, unread {unread}", push.tag);
            self.sent.borrow_mut().push(sent);
            Ok(())
        }

        fn forget(&self, _phone: &Endpoint) {}
    }

    fn at(secs: i64) -> Timestamp {
        Timestamp::from_second(secs).unwrap()
    }

    fn watched(id: &str, last_seen_at: Option<Timestamp>) -> Thread {
        Thread {
            thread_id: id.into(),
            last_seen_at,
            ..Thread::default()
        }
    }

    #[test]
    fn once_apple_is_back_each_phone_gets_only_the_latest_alert_of_threads_still_unread() {
        let alerts = Alerts::new(
            TwoPhones::default(),
            Saved::only_in_memory(Record::default()),
        );
        let finished = Notice {
            kind: Kind::Finished,
            work_duration: None,
            happened_at: at(100),
        };
        *alerts.service.apple_is_unreachable.borrow_mut() = true;
        for id in ["seen", "archived", "unread", "unread"] {
            alerts.queue_notice(&finished, &watched(id, None), at(100));
            alerts.deliver(|| at(100));
        }
        *alerts.service.apple_is_unreachable.borrow_mut() = false;
        alerts.mark_seen_threads_as_read(&[
            watched("seen", Some(at(100))),
            watched("unread", Some(at(99))),
        ]);

        alerts.deliver(|| at(129));
        assert!(alerts.service.sent.borrow().is_empty());
        alerts.deliver(|| at(130));
        alerts.deliver(|| at(135));
        assert_eq!(
            alerts.service.sent.take(),
            ["4 to iphone, unread 4", "4 to ipad, unread 4"]
        );
        assert_eq!(alerts.record().newest_first().count(), 4);
    }

    #[test]
    fn pause_after_a_failure_starts_when_the_failure_is_known() {
        let alerts = Alerts::new(
            TwoPhones::default(),
            Saved::only_in_memory(Record::default()),
        );
        alerts.queue_alert_about_the_notifier("title".into(), "body".into(), at(100));
        *alerts.service.apple_is_unreachable.borrow_mut() = true;
        let looks_at_the_clock = Cell::new(0);
        alerts.deliver(|| {
            let twenty_seconds_apart = 100 + 20 * looks_at_the_clock.get();
            looks_at_the_clock.set(looks_at_the_clock.get() + 1);
            at(twenty_seconds_apart)
        });
        *alerts.service.apple_is_unreachable.borrow_mut() = false;

        alerts.deliver(|| at(149));
        assert!(alerts.service.sent.borrow().is_empty());
        alerts.deliver(|| at(150));
        assert_eq!(alerts.service.sent.borrow().len(), 2);
    }

    const LONGER_THAN_ANY_STEP_OF_A_TEST: Duration = Duration::from_secs(10);

    struct SlowApple {
        started: Sender<String>,
        may_finish: Mutex<Receiver<()>>,
    }

    impl PushService for SlowApple {
        fn phones(&self) -> Vec<Endpoint> {
            vec!["iphone".into()]
        }

        fn send(&self, _phone: &Endpoint, push: &Push, _now: Timestamp) -> Result<(), PushError> {
            self.started.send(push.tag.clone()).unwrap();
            let may_finish = self.may_finish.lock().unwrap();
            may_finish
                .recv_timeout(LONGER_THAN_ANY_STEP_OF_A_TEST)
                .unwrap();
            Ok(())
        }

        fn forget(&self, _phone: &Endpoint) {}
    }

    #[test]
    fn checks_go_on_while_an_alert_is_being_sent() {
        let (started, sends) = channel();
        let (finish, may_finish) = channel();
        let service = SlowApple {
            started,
            may_finish: Mutex::new(may_finish),
        };
        let alerts = Arc::new(Alerts::new(
            service,
            Saved::only_in_memory(Record::default()),
        ));
        let delivering = Arc::clone(&alerts);
        thread::spawn(move || delivering.keep_delivering());
        let next_send = || sends.recv_timeout(LONGER_THAN_ANY_STEP_OF_A_TEST);
        let finished = |id| {
            let now = Timestamp::now();
            let notice = Notice {
                kind: Kind::Finished,
                work_duration: None,
                happened_at: now,
            };
            alerts.queue_notice(&notice, &watched(id, None), now);
        };

        finished("first");
        assert_eq!(next_send().as_deref(), Ok("1"));
        finished("read-before-its-turn");
        finished("still-unread");
        alerts.mark_seen_threads_as_read(&[watched("still-unread", None)]);
        finish.send(()).unwrap();
        assert_eq!(next_send().as_deref(), Ok("3"));
        finish.send(()).unwrap();
    }
}
