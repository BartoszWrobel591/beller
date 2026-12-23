use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use jiff::{SignedDuration, Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};

use crate::config::QuietHours;
use crate::engine::{Notice, Thread, alert_text};
use crate::phones::Phones;
use crate::push::{
    ApplePush, HiddenPush, KEEP_HIDDEN_PUSH_FOR_AN_OFFLINE_PHONE, Push, PushError, UnreadList,
};
use crate::saved::Saved;

const UNDELIVERED_ALERT_MAX_AGE: SignedDuration = SignedDuration::from_hours(6);
const SHORTEST_RETRY: SignedDuration = SignedDuration::from_secs(10);
const PAUSE_BEFORE_A_HIDDEN_PUSH: SignedDuration = SignedDuration::from_secs(35);
const LONGEST_RENEWAL: Duration = Duration::from_secs(15);
const ALERT_ABOUT_THE_NOTIFIER: &str = "notifier";
const HISTORY_MAX_ALERTS: usize = 200;

pub const TIME_TO_RENEW: RenewalWait =
    KEEP_HIDDEN_PUSH_FOR_AN_OFFLINE_PHONE.saturating_add(LONGEST_RENEWAL);

pub type Endpoint = String;
pub type RenewalWait = Duration;

pub trait PushService {
    fn phones(&self) -> Vec<Endpoint>;
    fn phones_ready_for_hidden_push(&self) -> Vec<Endpoint>;
    fn send(&self, phone: &Endpoint, push: &Push, now: Timestamp) -> Result<(), PushError>;
    fn send_hidden(
        &self,
        phone: &Endpoint,
        push: &HiddenPush,
        now: Timestamp,
    ) -> Result<RenewalWait, PushError>;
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

    fn phones_ready_for_hidden_push(&self) -> Vec<Endpoint> {
        self.phones.ready_for_hidden_push()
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

    fn send_hidden(
        &self,
        phone: &Endpoint,
        push: &HiddenPush,
        now: Timestamp,
    ) -> Result<RenewalWait, PushError> {
        let refused = |error: anyhow::Error| PushError::Refused(format!("{error:#}"));
        let known = self
            .phones
            .with_endpoint(phone)
            .ok_or(PushError::PhoneGone)?;
        if !self.phones.use_up_readiness(phone).map_err(refused)? {
            let reason = "the phone has not renewed since its last hidden push";
            return Err(PushError::Refused(reason.to_owned()));
        }
        match self.apple.send_hidden(&known, push, now) {
            Ok(())
            | Err(PushError::RetryLater {
                may_have_arrived: true,
                ..
            }) => Ok(TIME_TO_RENEW),
            Err(not_sent) => {
                self.phones.give_back_readiness(phone).map_err(refused)?;
                Err(not_sent)
            }
        }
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

    fn phones_ready_for_hidden_push(&self) -> Vec<Endpoint> {
        self.phones()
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

    fn send_hidden(
        &self,
        _phone: &Endpoint,
        push: &HiddenPush,
        _now: Timestamp,
    ) -> Result<RenewalWait, PushError> {
        println!(
            "--- would close alerts {} ---\n[unread] {}\n",
            push.tags_to_close.join(", "),
            push.unread_count
        );
        Ok(RenewalWait::ZERO)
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

    fn unread_ids<Ids: FromIterator<u64>>(&self) -> Ids {
        let unread = self.alerts.iter().filter(|alert| alert.unread);
        unread.map(|alert| alert.id).collect()
    }

    fn is_unread(&self, id: u64) -> bool {
        self.alerts
            .iter()
            .any(|alert| alert.id == id && alert.unread)
    }

    fn unread_list(&self) -> UnreadList {
        UnreadList {
            ids: self.unread_ids(),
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

enum Errand {
    Show { alert_id: u64 },
    Close { alert_ids: BTreeSet<u64> },
}

struct Delivery {
    phone: Endpoint,
    errand: Errand,
    queued_at: Timestamp,
}

#[derive(Debug, PartialEq, Eq)]
enum AnyPush {
    Alert(Push),
    Hidden(HiddenPush),
}

struct Queue {
    record: Saved<Record>,
    outbox: VecDeque<Delivery>,
    retry_at: Option<Timestamp>,
    renewals_end_by: HashMap<Endpoint, Timestamp>,
    shown_on_phones: BTreeSet<u64>,
    last_push_at: Timestamp,
}

impl Queue {
    fn change_record(&mut self, change: impl FnOnce(&mut Record)) {
        if let Err(error) = self.record.change(change) {
            eprintln!("cannot remember the alerts: {error:#}");
        }
    }

    fn time_to_next_delivery(&self, now: Timestamp) -> Option<Duration> {
        let renewal_ends_by = |delivery: &Delivery| self.renewals_end_by.get(&delivery.phone);
        let first_phone_is_free_at = self.outbox.iter().map(renewal_ends_by).min()?;
        let due_at = self.retry_at.max(first_phone_is_free_at.copied());
        let time_until_due = due_at.map(|due_at| due_at.duration_since(now));
        let time_until_due = time_until_due.and_then(|time| Duration::try_from(time).ok());
        Some(time_until_due.unwrap_or_default())
    }

    fn take_next_delivery(&mut self, now: Timestamp) -> Option<(Delivery, AnyPush)> {
        while self.time_to_next_delivery(now)? == Duration::ZERO {
            self.renewals_end_by.retain(|_, ends_by| *ends_by > now);
            let phone_is_free =
                |delivery: &Delivery| !self.renewals_end_by.contains_key(&delivery.phone);
            let next = self.outbox.iter().position(phone_is_free)?;
            let delivery = self.outbox.remove(next)?;
            if now.duration_since(delivery.queued_at) > UNDELIVERED_ALERT_MAX_AGE {
                eprintln!("dropped an undelivered alert: too old to be useful");
                continue;
            }
            if let Some(push) = self.push_for(&delivery.errand) {
                self.last_push_at = now;
                return Some((delivery, push));
            }
        }
        None
    }

    fn push_for(&mut self, errand: &Errand) -> Option<AnyPush> {
        match errand {
            Errand::Show { alert_id } => {
                let push = self.record.push_for(*alert_id)?;
                if self.record.is_unread(*alert_id) {
                    self.shown_on_phones.insert(*alert_id);
                }
                Some(AnyPush::Alert(push))
            }
            Errand::Close { alert_ids } => Some(AnyPush::Hidden(HiddenPush {
                tags_to_close: alert_ids.iter().map(u64::to_string).collect(),
                unread_count: self.record.unread_list().ids.len(),
            })),
        }
    }

    fn take_read_alerts_to_close(&mut self, now: Timestamp) -> Option<BTreeSet<u64>> {
        let pushes_have_settled = self.outbox.is_empty()
            && now.duration_since(self.last_push_at) >= PAUSE_BEFORE_A_HIDDEN_PUSH;
        if !pushes_have_settled {
            return None;
        }
        let unread: BTreeSet<u64> = self.record.unread_ids();
        let read = self.shown_on_phones.difference(&unread).copied();
        let read: BTreeSet<u64> = read.collect();
        self.shown_on_phones.retain(|id| unread.contains(id));
        (!read.is_empty()).then_some(read)
    }
}

pub struct Alerts<Service: PushService> {
    service: Service,
    queue: Mutex<Queue>,
    outbox_changed: Condvar,
}

impl<Service: PushService> Alerts<Service> {
    pub fn new(service: Service, record: Saved<Record>, now: Timestamp) -> Self {
        Self {
            service,
            queue: Mutex::new(Queue {
                shown_on_phones: record.unread_ids(),
                record,
                outbox: VecDeque::new(),
                retry_at: None,
                renewals_end_by: HashMap::new(),
                last_push_at: now,
            }),
            outbox_changed: Condvar::new(),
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

    pub fn close_read_alerts_on_phones(&self, now: Timestamp) {
        let Some(alert_ids) = self.queue().take_read_alerts_to_close(now) else {
            return;
        };
        let ready = self.service.phones_ready_for_hidden_push();
        eprintln!(
            "read alerts to close: {}; phones ready for it: {} of {}",
            alert_ids.len(),
            ready.len(),
            self.service.phones().len()
        );
        self.queue()
            .outbox
            .extend(ready.into_iter().map(|phone| Delivery {
                phone,
                errand: Errand::Close {
                    alert_ids: alert_ids.clone(),
                },
                queued_at: now,
            }));
        self.outbox_changed.notify_one();
    }

    pub fn expect_renewal(&self, phone: &Endpoint, wait: RenewalWait, now: Timestamp) {
        let ends_by = now + wait;
        self.queue().renewals_end_by.insert(phone.clone(), ends_by);
    }

    pub fn end_renewal(&self, replaced: &Endpoint, renewed: &Endpoint, now: Timestamp) {
        let mut queue = self.queue();
        queue.last_push_at = now;
        queue.renewals_end_by.remove(replaced);
        for delivery in &mut queue.outbox {
            if delivery.phone == *replaced {
                delivery.phone.clone_from(renewed);
            }
        }
        self.outbox_changed.notify_one();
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
                errand: Errand::Show { alert_id },
                queued_at: now,
            }));
        self.outbox_changed.notify_one();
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
                    let woken = self.outbox_changed.wait_timeout(queue, time);
                    woken.unwrap_or_else(PoisonError::into_inner).0
                }
                None => {
                    let woken = self.outbox_changed.wait(queue);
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
            let sent = match &push {
                AnyPush::Alert(push) => self.service.send(&delivery.phone, push, now),
                AnyPush::Hidden(push) => self
                    .service
                    .send_hidden(&delivery.phone, push, now)
                    .map(|wait| self.expect_renewal(&delivery.phone, wait, clock())),
            };
            let answered_at = clock();
            self.queue().last_push_at = answered_at;
            match sent {
                Ok(()) => {}
                Err(PushError::Refused(reason)) => {
                    eprintln!("could not send a push: {reason}");
                }
                Err(PushError::PhoneGone) => {
                    eprintln!("a phone no longer takes alerts, so it is forgotten");
                    self.service.forget(&delivery.phone);
                    let is_for_another_phone = |queued: &Delivery| queued.phone != delivery.phone;
                    self.queue().outbox.retain(is_for_another_phone);
                }
                Err(PushError::RetryLater { after, reason, .. }) => {
                    let after = after.max(SHORTEST_RETRY);
                    eprintln!("{reason}; trying again in {}s", after.as_secs());
                    let mut queue = self.queue();
                    queue.retry_at = Some(answered_at + after);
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
    use crate::phones::tests::phones_with_one;

    #[derive(Default)]
    struct TwoPhones {
        sent: RefCell<Vec<String>>,
        apple_is_unreachable: RefCell<bool>,
    }

    impl PushService for TwoPhones {
        fn phones(&self) -> Vec<Endpoint> {
            vec!["iphone".into(), "ipad".into()]
        }

        fn phones_ready_for_hidden_push(&self) -> Vec<Endpoint> {
            vec!["iphone".into()]
        }

        fn send_hidden(
            &self,
            phone: &Endpoint,
            push: &HiddenPush,
            _now: Timestamp,
        ) -> Result<RenewalWait, PushError> {
            let tags = push.tags_to_close.join(",");
            let sent = format!("close {tags} on {phone}, {} unread", push.unread_count);
            self.sent.borrow_mut().push(sent);
            Ok(Duration::from_secs(30))
        }

        fn send(&self, phone: &Endpoint, push: &Push, _now: Timestamp) -> Result<(), PushError> {
            if *self.apple_is_unreachable.borrow() {
                return Err(PushError::RetryLater {
                    after: SignedDuration::from_secs(30),
                    reason: "busy".into(),
                    may_have_arrived: false,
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

    fn finished_at(secs: i64) -> Notice {
        Notice {
            kind: Kind::Finished,
            work_duration: None,
            happened_at: at(secs),
        }
    }

    fn alerts_at(secs: i64) -> Alerts<TwoPhones> {
        let nothing_saved = Saved::only_in_memory(Record::default());
        Alerts::new(TwoPhones::default(), nothing_saved, at(secs))
    }

    impl Alerts<TwoPhones> {
        fn check(&self, threads: &[Thread], secs: i64) -> Vec<String> {
            self.mark_seen_threads_as_read(threads);
            self.close_read_alerts_on_phones(at(secs));
            self.deliver(|| at(secs));
            self.service.sent.take()
        }
    }

    #[test]
    fn read_alert_is_closed_once_after_a_pause_and_only_on_a_ready_phone() {
        let alerts = alerts_at(0);
        let (unread, read) = (watched("other", None), watched("thread", Some(at(105))));
        alerts.queue_notice(&finished_at(90), &unread, at(90));
        alerts.queue_notice(&finished_at(100), &watched("thread", None), at(100));
        alerts.queue_alert_about_the_notifier("title".into(), "body".into(), at(100));
        alerts.deliver(|| at(100));
        alerts.service.sent.take();

        let threads = [unread, read];
        assert!(alerts.check(&threads, 134).is_empty());
        assert_eq!(alerts.check(&threads, 135), ["close 2 on iphone, 1 unread"]);
        assert!(alerts.check(&threads, 1000).is_empty());
    }

    #[test]
    fn alert_shown_before_a_restart_is_closed_once_it_is_read() {
        let before = alerts_at(0);
        before.queue_notice(&finished_at(100), &watched("thread", None), at(100));
        let record = Saved::only_in_memory(before.record());
        let after = Alerts::new(TwoPhones::default(), record, at(200));

        let read = [watched("thread", Some(at(210)))];
        assert!(after.check(&read, 234).is_empty());
        assert_eq!(after.check(&read, 235), ["close 1 on iphone, 0 unread"]);
    }

    #[test]
    fn pause_before_the_next_hidden_push_starts_when_the_phone_has_renewed() {
        let alerts = alerts_at(0);
        for id in ["first", "second"] {
            alerts.queue_notice(&finished_at(100), &watched(id, None), at(100));
        }
        alerts.deliver(|| at(100));
        alerts.service.sent.take();

        let first_read = [watched("first", Some(at(150))), watched("second", None)];
        assert_eq!(
            alerts.check(&first_read, 150),
            ["close 1 on iphone, 1 unread"]
        );
        let iphone = "iphone".to_owned();
        alerts.end_renewal(&iphone, &iphone, at(162));
        let both_read = ["first", "second"].map(|id| watched(id, Some(at(170))));
        assert!(alerts.check(&both_read, 196).is_empty());
        assert_eq!(
            alerts.check(&both_read, 197),
            ["close 2 on iphone, 0 unread"]
        );
    }

    #[test]
    fn alerts_wait_while_their_phone_renews_and_then_go_to_its_new_address() {
        let alerts = alerts_at(0);
        let queue = |secs| {
            alerts.queue_notice(&finished_at(secs), &watched("thread", None), at(secs));
            alerts.deliver(|| at(secs));
            alerts.service.sent.take()
        };
        let iphone = "iphone".to_owned();
        alerts.expect_renewal(&iphone, Duration::from_secs(30), at(100));
        assert_eq!(queue(110), ["1 to ipad, unread 1"]);
        alerts.end_renewal(&iphone, &"renewed".to_owned(), at(111));
        alerts.deliver(|| at(111));
        assert_eq!(alerts.service.sent.take(), ["1 to renewed, unread 1"]);

        alerts.expect_renewal(&iphone, Duration::from_secs(30), at(200));
        assert_eq!(queue(229), ["2 to ipad, unread 2"]);
        alerts.deliver(|| at(230));
        assert_eq!(alerts.service.sent.take(), ["2 to iphone, unread 2"]);
    }

    #[test]
    fn phone_that_has_not_renewed_gets_no_hidden_push() {
        let to_phones = ToPhones::new(phones_with_one(), None).unwrap();
        let push = HiddenPush {
            tags_to_close: vec!["1".into()],
            unread_count: 0,
        };
        let phone = &to_phones.phones()[0];
        let sent = to_phones.send_hidden(phone, &push, at(100));
        assert!(matches!(sent, Err(PushError::Refused(_))));
    }

    #[test]
    fn once_apple_is_back_each_phone_gets_only_the_latest_alert_of_threads_still_unread() {
        let alerts = alerts_at(0);
        *alerts.service.apple_is_unreachable.borrow_mut() = true;
        for id in ["seen", "archived", "unread", "unread"] {
            alerts.queue_notice(&finished_at(100), &watched(id, None), at(100));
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
        let alerts = alerts_at(0);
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

        fn phones_ready_for_hidden_push(&self) -> Vec<Endpoint> {
            Vec::new()
        }

        fn send_hidden(
            &self,
            _phone: &Endpoint,
            _push: &HiddenPush,
            _now: Timestamp,
        ) -> Result<RenewalWait, PushError> {
            Ok(RenewalWait::ZERO)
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
            Timestamp::now(),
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
