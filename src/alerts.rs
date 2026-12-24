use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use jiff::{SignedDuration, Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};

use crate::config::QuietHours;
use crate::engine::{Notice, Thread, alert_text};
use crate::phones::{Phone, PhoneId, Phones};
use crate::push::{ApplePush, HiddenPush, NewestTags, NotSent, Push, PushError, UnreadList};
use crate::saved::Saved;

const UNDELIVERED_ALERT_MAX_AGE: SignedDuration = SignedDuration::from_hours(6);
const SHORTEST_RETRY: SignedDuration = SignedDuration::from_secs(10);
const PAUSE_BEFORE_A_HIDDEN_PUSH: SignedDuration = SignedDuration::from_secs(35);
const ALERT_ABOUT_THE_NOTIFIER: &str = "notifier";
const HISTORY_MAX_ALERTS: usize = 200;
const TIME_TO_RENEW: SignedDuration = SignedDuration::from_secs(20);

pub type Endpoint = String;

struct Retry {
    after: SignedDuration,
    reason: String,
}

#[derive(Default)]
pub struct HiddenPushOutcome {
    phones_that_renew: Vec<PhoneId>,
    retry: Option<Retry>,
}

pub trait PushService {
    fn phones(&self) -> Vec<PhoneId>;
    fn send(&self, phone: PhoneId, push: &Push, now: Timestamp) -> Result<(), PushError>;
    fn send_hidden_to_ready_phones(&self, push: &HiddenPush, now: Timestamp) -> HiddenPushOutcome;
}

pub struct ToPhones {
    pub phones: Phones,
    apple: ApplePush,
    quiet_hours: Option<QuietHours>,
}

impl ToPhones {
    pub fn new(phones: Phones, quiet_hours: Option<QuietHours>) -> anyhow::Result<Self> {
        Ok(Self {
            apple: ApplePush::new(phones.keys())?,
            phones,
            quiet_hours,
        })
    }

    fn forget(&self, phone: &Phone) {
        eprintln!("a phone no longer takes alerts at its address, so the address is forgotten");
        if let Err(error) = self.phones.remove(phone.endpoint().as_str()) {
            eprintln!("cannot forget a phone: {error:#}");
        }
    }
}

impl PushService for ToPhones {
    fn phones(&self) -> Vec<PhoneId> {
        self.phones.ids()
    }

    fn send(&self, phone: PhoneId, push: &Push, now: Timestamp) -> Result<(), PushError> {
        let local_time = ZonedDateTime::now().time();
        let quiet = self
            .quiet_hours
            .is_some_and(|quiet_hours| quiet_hours.include(local_time));
        while let Some(subscription) = self.phones.current_subscription(phone) {
            match self.apple.send(&subscription, push, quiet, now) {
                Err(PushError::PhoneGone) => self.forget(&subscription),
                answer => return answer,
            }
        }
        Err(PushError::PhoneGone)
    }

    fn send_hidden_to_ready_phones(&self, push: &HiddenPush, now: Timestamp) -> HiddenPushOutcome {
        let mut outcome = HiddenPushOutcome::default();
        let ready = self.phones.ready_for_hidden_push();
        eprintln!(
            "closing read alerts on {} of {} phones",
            ready.len(),
            self.phones.ids().len()
        );
        for phone in ready {
            let permit = match self.phones.take_permit(phone) {
                Ok(Some(permit)) => permit,
                Ok(None) => continue,
                Err(error) => {
                    eprintln!("cannot use up a permit: {error:#}");
                    continue;
                }
            };
            let Err(not_sent) = self.apple.send_hidden(permit, push, now) else {
                outcome.phones_that_renew.push(phone);
                continue;
            };
            let NotSent { permit, error } = *not_sent;
            match error {
                PushError::PhoneGone => self.forget(permit.phone()),
                PushError::Refused(reason) => eprintln!("could not send a push: {reason}"),
                PushError::RetryLater { after, reason, .. } => {
                    if let Err(error) = self.phones.give_back(permit) {
                        eprintln!("cannot give back a permit: {error:#}");
                    }
                    outcome.retry = Some(Retry { after, reason });
                    break;
                }
            }
        }
        let renewed_already = self.phones.ready_for_hidden_push();
        let still_renews = |phone: &PhoneId| !renewed_already.contains(phone);
        outcome.phones_that_renew.retain(still_renews);
        outcome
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
        match service.send(*phone, &test, now) {
            Ok(()) => {}
            Err(PushError::PhoneGone) => {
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
    fn phones(&self) -> Vec<PhoneId> {
        vec![PhoneId::unique()]
    }

    fn send(&self, _phone: PhoneId, push: &Push, _now: Timestamp) -> Result<(), PushError> {
        let link = push
            .thread_link
            .as_ref()
            .map_or(String::new(), |link| format!("\n[opens] {link}"));
        let unread = push.unread.as_ref().map_or(String::new(), |unread| {
            format!("\n[unread] {}", NewestTags::of(&unread.ids).joined(", "))
        });
        println!(
            "--- would send alert {} ---\n{}\n{}{link}{unread}\n",
            push.tag, push.title, push.body
        );
        Ok(())
    }

    fn send_hidden_to_ready_phones(&self, push: &HiddenPush, _now: Timestamp) -> HiddenPushOutcome {
        println!(
            "--- would close alerts {} ---\n[unread] {}\n",
            push.tags_to_close.joined(", "),
            push.unread_count
        );
        HiddenPushOutcome::default()
    }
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
    #[serde(
        default,
        with = "jiff::fmt::serde::timestamp::millisecond::optional",
        skip_serializing_if = "Option::is_none"
    )]
    on_phones_since: Option<Timestamp>,
}

impl Alert {
    fn is_read_but_on_phones(&self) -> bool {
        !self.unread && self.on_phones_since.is_some()
    }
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

    fn unread_ids(&self) -> impl Iterator<Item = u64> {
        let unread = self.alerts.iter().filter(|alert| alert.unread);
        unread.map(|alert| alert.id)
    }

    fn read_ids_on_phones(&self) -> Vec<u64> {
        let on_phones = |alert: &&Alert| alert.is_read_but_on_phones();
        let read = self.alerts.iter().filter(on_phones);
        read.map(|alert| alert.id).collect()
    }

    fn note_shown_on_phones(&mut self, id: u64, now: Timestamp) {
        for alert in &mut self.alerts {
            if alert.id == id && alert.thread_id.is_some() {
                alert.on_phones_since.get_or_insert(now);
            }
        }
    }

    fn note_closed(&mut self, was_closed: impl Fn(&Alert) -> bool) {
        for alert in &mut self.alerts {
            if was_closed(alert) {
                alert.on_phones_since = None;
            }
        }
    }

    fn unread_list(&self) -> UnreadList {
        UnreadList {
            ids: self.unread_ids().collect(),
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
            on_phones_since: None,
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
            on_phones_since: None,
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
    phone: PhoneId,
    alert_id: u64,
    queued_at: Timestamp,
}

enum Task {
    Show(Delivery, Push),
    Close(Vec<u64>, HiddenPush),
}

struct Queue {
    record: Saved<Record>,
    outbox: VecDeque<Delivery>,
    retry_at: Option<Timestamp>,
    renewals_end_by: HashMap<PhoneId, Timestamp>,
    last_push_at: Timestamp,
}

impl Queue {
    fn change_record(&mut self, change: impl FnOnce(&mut Record)) {
        if let Err(error) = self.record.change(change) {
            eprintln!("cannot remember the alerts: {error:#}");
        }
    }

    fn add_alert(
        &mut self,
        phones: Vec<PhoneId>,
        add_alert: impl FnOnce(&mut Record),
        now: Timestamp,
    ) {
        self.change_record(add_alert);
        let alert_id = self.record.last_id;
        self.outbox.extend(phones.into_iter().map(|phone| Delivery {
            phone,
            alert_id,
            queued_at: now,
        }));
    }

    fn due_at(&self, delivery: &Delivery) -> Timestamp {
        let renewal_ends_by = self.renewals_end_by.get(&delivery.phone).copied();
        let due_at = self.retry_at.max(renewal_ends_by);
        due_at.unwrap_or(delivery.queued_at)
    }

    fn next_task_is_due_at(&self) -> Option<Timestamp> {
        if !self.outbox.is_empty() {
            return self.outbox.iter().map(|queued| self.due_at(queued)).min();
        }
        let pause_ends_at = self.last_push_at + PAUSE_BEFORE_A_HIDDEN_PUSH;
        let has_alerts_to_close = !self.record.read_ids_on_phones().is_empty();
        has_alerts_to_close.then(|| {
            self.retry_at
                .map_or(pause_ends_at, |retry| retry.max(pause_ends_at))
        })
    }

    fn take_next_task(&mut self, now: Timestamp) -> Option<Task> {
        while self.next_task_is_due_at()? <= now {
            let is_due = |queued: &Delivery| self.due_at(queued) <= now;
            let Some(next) = self.outbox.iter().position(is_due) else {
                let alert_ids = self.record.read_ids_on_phones();
                let push = HiddenPush {
                    tags_to_close: NewestTags::of(&alert_ids),
                    unread_count: self.record.unread_ids().count(),
                };
                return Some(Task::Close(alert_ids, push));
            };
            let delivery = self.outbox.remove(next)?;
            if now.duration_since(delivery.queued_at) > UNDELIVERED_ALERT_MAX_AGE {
                eprintln!("dropped an undelivered push: too old to be useful");
            } else if let Some(push) = self.record.push_for(delivery.alert_id) {
                return Some(Task::Show(delivery, push));
            }
        }
        None
    }

    fn finish_showing(&mut self, shown: Delivery, sent: Result<(), PushError>, now: Timestamp) {
        self.last_push_at = now;
        match sent {
            Ok(()) => self.change_record(|record| {
                record.note_shown_on_phones(shown.alert_id, now);
                let closed_by_the_new_one = now - PAUSE_BEFORE_A_HIDDEN_PUSH;
                record.note_closed(|alert| {
                    !alert.unread && alert.on_phones_since <= Some(closed_by_the_new_one)
                });
            }),
            Err(PushError::Refused(reason)) => eprintln!("could not send a push: {reason}"),
            Err(PushError::PhoneGone) => self.outbox.retain(|queued| queued.phone != shown.phone),
            Err(PushError::RetryLater { after, reason, .. }) => {
                self.outbox.push_front(shown);
                self.retry_later(Retry { after, reason }, now);
            }
        }
    }

    fn finish_closing(&mut self, closed: &[u64], outcome: HiddenPushOutcome, now: Timestamp) {
        self.last_push_at = now;
        for phone in outcome.phones_that_renew {
            self.renewals_end_by.insert(phone, now + TIME_TO_RENEW);
        }
        match outcome.retry {
            Some(retry) => self.retry_later(retry, now),
            None => self.change_record(|record| {
                record.note_closed(|alert| closed.contains(&alert.id));
            }),
        }
    }

    fn retry_later(&mut self, retry: Retry, now: Timestamp) {
        let after = retry.after.max(SHORTEST_RETRY);
        eprintln!("{}; trying again in {}s", retry.reason, after.as_secs());
        self.retry_at = Some(now + after);
    }

    fn end_renewal(&mut self, phone: PhoneId, now: Timestamp) {
        self.last_push_at = now;
        self.renewals_end_by.remove(&phone);
    }
}

pub struct Alerts<Service: PushService> {
    pub service: Service,
    queue: Mutex<Queue>,
    queue_changed: Condvar,
}

impl<Service: PushService> Alerts<Service> {
    pub fn new(service: Service, record: Saved<Record>, now: Timestamp) -> Self {
        Self {
            service,
            queue: Mutex::new(Queue {
                record,
                outbox: VecDeque::new(),
                retry_at: None,
                renewals_end_by: HashMap::new(),
                last_push_at: now,
            }),
            queue_changed: Condvar::new(),
        }
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change_queue<R>(&self, change: impl FnOnce(&mut Queue) -> R) -> R {
        let result = change(&mut self.queue());
        self.queue_changed.notify_one();
        result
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

    fn queue_for_every_phone(&self, now: Timestamp, add_alert: impl FnOnce(&mut Record)) {
        let phones = self.service.phones();
        if phones.is_empty() {
            eprintln!("no phone takes alerts yet: open the app on your iPhone to turn them on");
        }
        self.change_queue(|queue| queue.add_alert(phones, add_alert, now));
    }

    pub fn mark_seen_threads_as_read(&self, threads: &[Thread]) {
        let still_unread = |alert: &Alert| {
            threads.iter().any(|thread| {
                alert.thread_id.as_ref() == Some(&thread.thread_id)
                    && !thread.was_seen_since(alert.happened_at)
            })
        };
        self.change_queue(|queue| {
            queue.change_record(|record| record.mark_as_read(|alert| !still_unread(alert)));
        });
    }

    pub fn expect_renewal(&self, phone: PhoneId, now: Timestamp) {
        self.change_queue(|queue| queue.renewals_end_by.insert(phone, now + TIME_TO_RENEW));
    }

    pub fn keep_delivering(&self) -> ! {
        loop {
            self.wait_until_a_task_is_due();
            self.deliver(Timestamp::now);
        }
    }

    fn wait_until_a_task_is_due(&self) {
        let mut queue = self.queue();
        loop {
            let now = Timestamp::now();
            queue = match queue.next_task_is_due_at() {
                Some(due_at) if due_at <= now => return,
                Some(due_at) => {
                    let time = due_at.duration_since(now).unsigned_abs();
                    let woken = self.queue_changed.wait_timeout(queue, time);
                    woken.unwrap_or_else(PoisonError::into_inner).0
                }
                None => {
                    let woken = self.queue_changed.wait(queue);
                    woken.unwrap_or_else(PoisonError::into_inner)
                }
            };
        }
    }

    fn deliver(&self, clock: impl Fn() -> Timestamp) {
        while let Some(task) = self.change_queue(|queue| queue.take_next_task(clock())) {
            match task {
                Task::Show(delivery, push) => {
                    let sent = self.service.send(delivery.phone, &push, clock());
                    self.change_queue(|queue| queue.finish_showing(delivery, sent, clock()));
                }
                Task::Close(alert_ids, push) => {
                    let outcome = self.service.send_hidden_to_ready_phones(&push, clock());
                    self.change_queue(|queue| queue.finish_closing(&alert_ids, outcome, clock()));
                }
            }
        }
    }
}

impl Alerts<ToPhones> {
    pub fn renew(&self, replaced: &Endpoint, renewed: Phone, now: Timestamp) -> anyhow::Result<()> {
        if let Some(phone) = self.service.phones.renew(replaced, renewed)? {
            self.change_queue(|queue| queue.end_renewal(phone, now));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;
    use crate::engine::Kind;

    struct TwoPhones {
        iphone: PhoneId,
        ipad: PhoneId,
        sent: RefCell<Vec<String>>,
        apple_is_unreachable: Cell<bool>,
    }

    impl TwoPhones {
        fn new() -> Self {
            Self {
                iphone: PhoneId::unique(),
                ipad: PhoneId::unique(),
                sent: RefCell::default(),
                apple_is_unreachable: Cell::default(),
            }
        }
    }

    impl PushService for TwoPhones {
        fn phones(&self) -> Vec<PhoneId> {
            vec![self.iphone, self.ipad]
        }

        fn send(&self, phone: PhoneId, push: &Push, _now: Timestamp) -> Result<(), PushError> {
            if self.apple_is_unreachable.get() {
                return Err(PushError::RetryLater {
                    after: SignedDuration::from_secs(30),
                    reason: "busy".into(),
                    may_have_arrived: false,
                });
            }
            let unread = NewestTags::of(&push.unread.as_ref().unwrap().ids).joined(",");
            let name = if phone == self.iphone {
                "iphone"
            } else {
                "ipad"
            };
            let sent = format!("{} to {name}, unread {unread}", push.tag);
            self.sent.borrow_mut().push(sent);
            Ok(())
        }

        fn send_hidden_to_ready_phones(
            &self,
            push: &HiddenPush,
            _now: Timestamp,
        ) -> HiddenPushOutcome {
            let tags = push.tags_to_close.joined(",");
            let sent = format!("close {tags}, {} unread", push.unread_count);
            self.sent.borrow_mut().push(sent);
            HiddenPushOutcome {
                phones_that_renew: vec![self.iphone],
                retry: None,
            }
        }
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

    fn finished(happened_at: Timestamp) -> Notice {
        Notice {
            kind: Kind::Finished,
            work_duration: None,
            happened_at,
        }
    }

    fn alerts_at(secs: i64) -> Alerts<TwoPhones> {
        let nothing_saved = Saved::only_in_memory(Record::default());
        Alerts::new(TwoPhones::new(), nothing_saved, at(secs))
    }

    impl Alerts<TwoPhones> {
        fn sent_at(&self, secs: i64) -> Vec<String> {
            self.deliver(|| at(secs));
            self.service.sent.take()
        }

        fn check(&self, threads: &[Thread], secs: i64) -> Vec<String> {
            self.mark_seen_threads_as_read(threads);
            self.sent_at(secs)
        }
    }

    #[test]
    fn read_alert_is_closed_once_after_a_pause() {
        let alerts = alerts_at(0);
        let (unread, read) = (watched("other", None), watched("thread", Some(at(105))));
        alerts.queue_notice(&finished(at(90)), &unread, at(90));
        alerts.queue_notice(&finished(at(100)), &watched("thread", None), at(100));
        alerts.queue_alert_about_the_notifier("title".into(), "body".into(), at(100));
        alerts.sent_at(100);

        let threads = [unread, read];
        assert!(alerts.check(&threads, 134).is_empty());
        assert_eq!(alerts.check(&threads, 135), ["close 2, 1 unread"]);
        assert!(alerts.check(&threads, 1000).is_empty());
    }

    #[test]
    fn alert_read_just_before_a_restart_is_closed_after_it() {
        let before = alerts_at(0);
        before.queue_notice(&finished(at(100)), &watched("thread", None), at(100));
        before.sent_at(100);
        let read = [watched("thread", Some(at(110)))];
        assert!(before.check(&read, 110).is_empty());

        let file = serde_json::to_string(&before.record()).unwrap();
        let record = Saved::only_in_memory(serde_json::from_str(&file).unwrap());
        let after = Alerts::new(TwoPhones::new(), record, at(120));
        assert!(after.check(&read, 154).is_empty());
        assert_eq!(after.check(&read, 155), ["close 1, 0 unread"]);
    }

    #[test]
    fn newer_alert_closes_an_older_one_itself_unless_ios_would_still_refuse() {
        for (pause, hidden_pushes) in [(34, vec!["close 1, 1 unread"]), (35, vec![])] {
            let alerts = alerts_at(0);
            for secs in [100, 100 + pause] {
                alerts.queue_notice(&finished(at(secs)), &watched("thread", None), at(secs));
                alerts.sent_at(secs);
            }
            let still_unread = [watched("thread", None)];
            assert_eq!(alerts.check(&still_unread, 200), hidden_pushes);
        }
    }

    #[test]
    fn pause_before_the_next_hidden_push_starts_when_the_phone_has_renewed() {
        let alerts = alerts_at(0);
        for id in ["first", "second"] {
            alerts.queue_notice(&finished(at(100)), &watched(id, None), at(100));
        }
        alerts.sent_at(100);

        let first_read = [watched("first", Some(at(150))), watched("second", None)];
        assert_eq!(alerts.check(&first_read, 150), ["close 1, 1 unread"]);
        alerts.queue().end_renewal(alerts.service.iphone, at(162));
        let both_read = ["first", "second"].map(|id| watched(id, Some(at(170))));
        assert!(alerts.check(&both_read, 196).is_empty());
        assert_eq!(alerts.check(&both_read, 197), ["close 2, 0 unread"]);
    }

    #[test]
    fn alerts_wait_while_their_phone_renews() {
        let alerts = alerts_at(0);
        let queue = |secs| {
            alerts.queue_notice(&finished(at(secs)), &watched("thread", None), at(secs));
            alerts.sent_at(secs)
        };
        let iphone = alerts.service.iphone;
        alerts.expect_renewal(iphone, at(100));
        assert_eq!(queue(110), ["1 to ipad, unread 1"]);
        alerts.queue().end_renewal(iphone, at(111));
        assert_eq!(alerts.sent_at(111), ["1 to iphone, unread 1"]);

        alerts.expect_renewal(iphone, at(200));
        assert_eq!(queue(219), ["2 to ipad, unread 2"]);
        assert_eq!(alerts.sent_at(220), ["2 to iphone, unread 2"]);
    }

    #[test]
    fn once_apple_is_back_each_phone_gets_only_alerts_that_still_matter() {
        let alerts = alerts_at(0);
        alerts.service.apple_is_unreachable.set(true);
        for id in ["seen", "archived", "unread", "unread"] {
            alerts.queue_notice(&finished(at(100)), &watched(id, None), at(100));
            alerts.deliver(|| at(100));
        }
        alerts.service.apple_is_unreachable.set(false);
        alerts.mark_seen_threads_as_read(&[
            watched("seen", Some(at(100))),
            watched("unread", Some(at(99))),
        ]);

        assert!(alerts.sent_at(129).is_empty());
        alerts.deliver(|| at(130));
        alerts.deliver(|| at(135));
        assert_eq!(
            alerts.service.sent.take(),
            ["4 to iphone, unread 4", "4 to ipad, unread 4"]
        );
        assert_eq!(alerts.record().newest_first().count(), 4);

        alerts.service.apple_is_unreachable.set(true);
        alerts.queue_notice(&finished(at(1000)), &watched("old", None), at(1000));
        alerts.deliver(|| at(1000));
        alerts.service.apple_is_unreachable.set(false);
        let six_hours_later = 1000 + 6 * 3600;
        assert!(alerts.sent_at(six_hours_later + 1).is_empty());
    }
}
