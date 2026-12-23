use std::collections::HashMap;

use jiff::{SignedDuration, Timestamp};

const T3_CODE_REPORTS_AN_OPEN_THREAD_EVERY: SignedDuration = SignedDuration::from_secs(60);
const TIME_FOR_A_REPORT_TO_ARRIVE: SignedDuration = SignedDuration::from_secs(1);
const NEWS_IN_A_NEW_THREAD_MAX_AGE: SignedDuration = SignedDuration::from_secs(60);
const SHORTEST_WORK: SignedDuration = SignedDuration::from_secs(1);
const JUST_AFTER: SignedDuration = SignedDuration::from_millis(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunState {
    Underway,
    Ended { how: RunEnd, at: Timestamp },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunEnd {
    Completed,
    CompletedSilently,
    Failed,
    StoppedByTheUser,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub id: String,
    pub state: RunState,
    pub started_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserRequest {
    pub id: String,
    pub asked_at: Timestamp,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Thread {
    pub thread_id: String,
    pub project: String,
    pub title: String,
    pub link: Option<String>,
    pub run: Option<Run>,
    pub last_seen_at: Option<Timestamp>,
    pub pending_user_request: Option<UserRequest>,
    pub awaits_background_work: bool,
}

impl Thread {
    pub fn was_seen_since(&self, moment: Timestamp) -> bool {
        self.last_seen_at.is_some_and(|seen| seen >= moment)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    NeedsInput,
    Finished,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub kind: Kind,
    pub work_duration: Option<SignedDuration>,
    pub happened_at: Timestamp,
}

#[derive(Clone, Copy)]
enum Work {
    NothingToAnnounce,
    Underway {
        started_at: Timestamp,
    },
    Ended {
        started_at: Timestamp,
        last_seen_while_held: Option<Timestamp>,
    },
}

impl Work {
    fn started_at(self) -> Option<Timestamp> {
        match self {
            Work::NothingToAnnounce => None,
            Work::Underway { started_at } | Work::Ended { started_at, .. } => Some(started_at),
        }
    }
}

struct ThreadMemory {
    last_seen_at: Option<Timestamp>,
    last_report_at: Option<Timestamp>,
    run_id: Option<String>,
    handled_requests: Vec<String>,
    latest_handled_end: Timestamp,
    work: Work,
    held_until: Option<Timestamp>,
}

impl ThreadMemory {
    fn of_a_new_thread(now: Timestamp) -> Self {
        Self {
            last_seen_at: None,
            last_report_at: None,
            run_id: None,
            handled_requests: Vec::new(),
            latest_handled_end: now - NEWS_IN_A_NEW_THREAD_MAX_AGE,
            work: Work::NothingToAnnounce,
            held_until: None,
        }
    }

    fn of_a_thread_with_everything_so_far_handled(thread: &Thread, now: Timestamp) -> Self {
        let mut memory = Self::of_a_new_thread(now);
        memory.last_seen_at = thread.last_seen_at;
        memory.last_report_at = thread.last_seen_at;
        let request = thread.pending_user_request.iter();
        memory.handled_requests = request.map(|request| request.id.clone()).collect();
        if let Some(run) = &thread.run {
            memory.run_id = Some(run.id.clone());
            match run.state {
                RunState::Ended { at, .. } => memory.finish_work(at),
                RunState::Underway => {
                    memory.work = Work::Underway {
                        started_at: run.started_at,
                    }
                }
            }
        }
        memory
    }

    fn finish_work(&mut self, ended_at: Timestamp) {
        self.latest_handled_end = self.latest_handled_end.max(ended_at);
        self.work = Work::NothingToAnnounce;
    }

    fn advance(&mut self, thread: &Thread, now: Timestamp) -> Vec<Notice> {
        if self.last_seen_at != thread.last_seen_at {
            self.last_seen_at = thread.last_seen_at;
            self.last_report_at = Some(now);
        }
        self.held_until = None;
        let request = self.request_to_announce(thread, now);
        let end_of_work = self.end_of_work_to_announce(thread, now);
        request.into_iter().chain(end_of_work).collect()
    }

    fn an_open_thread_is_reported_at(&self, moment: Timestamp) -> Timestamp {
        let next_regular_report = self
            .last_report_at
            .map(|report| report + T3_CODE_REPORTS_AN_OPEN_THREAD_EVERY);
        next_regular_report.map_or(moment, |report| report.max(moment))
    }

    fn must_wait_for_a_report(&mut self, reported_at: Timestamp, now: Timestamp) -> bool {
        let arrives_by = reported_at + TIME_FOR_A_REPORT_TO_ARRIVE;
        let must_wait = now < arrives_by;
        if must_wait {
            self.held_until = earliest(self.held_until, Some(arrives_by));
        }
        must_wait
    }

    fn request_to_announce(&mut self, thread: &Thread, now: Timestamp) -> Option<Notice> {
        let Some(request) = &thread.pending_user_request else {
            self.handled_requests.clear();
            return None;
        };
        if self.handled_requests.contains(&request.id) {
            return None;
        }
        let already_seen = thread.was_seen_since(request.asked_at);
        let reported_at = self.an_open_thread_is_reported_at(request.asked_at);
        if !already_seen && self.must_wait_for_a_report(reported_at, now) {
            return None;
        }
        self.handled_requests.push(request.id.clone());
        (!already_seen).then_some(Notice {
            kind: Kind::NeedsInput,
            work_duration: None,
            happened_at: request.asked_at,
        })
    }

    fn end_of_work_to_announce(&mut self, thread: &Thread, now: Timestamp) -> Option<Notice> {
        let run_id = thread.run.as_ref().map(|run| run.id.clone());
        let same_run_as_last_check = self.run_id == run_id;
        self.run_id = run_id;
        let Some(run) = &thread.run else {
            self.work = Work::NothingToAnnounce;
            return None;
        };

        let run_was_retried_in_place = same_run_as_last_check;
        let started_at = self
            .work
            .started_at()
            .unwrap_or(if run_was_retried_in_place {
                now
            } else {
                run.started_at
            });
        let RunState::Ended { how, at: ended_at } = run.state else {
            self.work = Work::Underway { started_at };
            return None;
        };
        let announceable_end = match how {
            RunEnd::Completed => Some(Kind::Finished),
            RunEnd::Failed => Some(Kind::Failed),
            RunEnd::CompletedSilently | RunEnd::StoppedByTheUser => None,
        };
        let end_was_noticed_before =
            same_run_as_last_check && matches!(self.work, Work::Ended { .. });
        if !end_was_noticed_before {
            if announceable_end.is_none() || ended_at <= self.latest_handled_end {
                self.finish_work(ended_at);
                return None;
            }
            self.work = Work::Ended {
                started_at,
                last_seen_while_held: None,
            };
        }

        let Work::Ended {
            started_at,
            last_seen_while_held,
        } = &mut self.work
        else {
            return None;
        };
        if thread.awaits_background_work {
            *last_seen_while_held = thread.last_seen_at;
            return None;
        }
        let (started_at, last_seen_while_held) = (*started_at, *last_seen_while_held);
        if self.must_wait_for_a_report(ended_at, now) {
            return None;
        }
        let happened_at = match last_seen_while_held {
            Some(seen_before_the_work_was_done) => {
                ended_at.max(seen_before_the_work_was_done + JUST_AFTER)
            }
            None => ended_at,
        };
        let work_duration = ended_at.duration_since(started_at);
        self.finish_work(ended_at);
        let kind = announceable_end.filter(|_| !thread.was_seen_since(happened_at))?;
        Some(Notice {
            kind,
            work_duration: Some(work_duration.max(SHORTEST_WORK)),
            happened_at,
        })
    }
}

fn earliest(one: Option<Timestamp>, other: Option<Timestamp>) -> Option<Timestamp> {
    one.into_iter().chain(other).min()
}

#[derive(Default)]
pub struct Watch {
    memories: Option<HashMap<String, ThreadMemory>>,
    held_until: Option<Timestamp>,
}

impl Watch {
    pub fn held_until(&self) -> Option<Timestamp> {
        self.held_until
    }

    pub fn check<'a>(
        &mut self,
        threads: &'a [Thread],
        now: Timestamp,
    ) -> Vec<(Notice, &'a Thread)> {
        let Some(memories) = &mut self.memories else {
            let remember = |thread: &Thread| {
                let memory = ThreadMemory::of_a_thread_with_everything_so_far_handled(thread, now);
                (thread.thread_id.clone(), memory)
            };
            self.memories = Some(threads.iter().map(remember).collect());
            return Vec::new();
        };
        self.held_until = None;
        let mut notices = Vec::new();
        for thread in threads {
            let memory = memories
                .entry(thread.thread_id.clone())
                .or_insert_with(|| ThreadMemory::of_a_new_thread(now));
            let new = memory.advance(thread, now);
            self.held_until = earliest(self.held_until, memory.held_until);
            notices.extend(new.into_iter().map(|notice| (notice, thread)));
        }
        notices
    }
}

fn format_duration(duration: SignedDuration) -> String {
    let secs = duration.as_secs();
    match secs {
        ..60 => format!("{secs}s"),
        60..3600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, secs % 3600 / 60),
    }
}

pub fn alert_text(notice: &Notice, thread: &Thread) -> (String, String) {
    let (icon, label) = match notice.kind {
        Kind::NeedsInput => ("❓", "Needs your input"),
        Kind::Finished => ("✅", "Finished"),
        Kind::Failed => ("❌", "Failed"),
    };
    let thread_title = match thread.title.trim() {
        "" => "Untitled thread",
        title => title,
    };
    let project = match thread.project.trim() {
        "" => String::new(),
        name => format!(" · {name}"),
    };
    let duration = notice.work_duration.map_or(String::new(), |duration| {
        format!("\nRan {}", format_duration(duration))
    });
    (
        format!("{icon} {label}{project}"),
        format!("{thread_title}{duration}"),
    )
}

#[cfg(test)]
mod tests {
    use super::RunEnd::{Completed, Failed};
    use super::*;

    fn at(secs: i64) -> Timestamp {
        Timestamp::from_second(secs).unwrap()
    }

    fn asks(request: Option<(&str, i64)>, last_seen_at: Option<i64>) -> Thread {
        Thread {
            pending_user_request: request.map(|(id, asked_at)| UserRequest {
                id: id.into(),
                asked_at: at(asked_at),
            }),
            last_seen_at: last_seen_at.map(at),
            ..run("r1", 0)
        }
    }

    type Announcement = (i64, Kind, Option<i64>);

    fn idle() -> Thread {
        Thread {
            thread_id: "t1".into(),
            title: "Fix login".into(),
            link: Some("https://app.t3.codes/threads/e/t1".into()),
            ..Thread::default()
        }
    }

    fn run(id: &str, started_at: i64) -> Thread {
        in_state(id, started_at, RunState::Underway)
    }

    fn ended(id: &str, started_at: i64, ended_at: i64, how: RunEnd) -> Thread {
        let at = at(ended_at);
        in_state(id, started_at, RunState::Ended { how, at })
    }

    fn in_state(id: &str, started_at: i64, state: RunState) -> Thread {
        Thread {
            run: Some(Run {
                id: id.into(),
                state,
                started_at: at(started_at),
            }),
            ..idle()
        }
    }

    fn announcements(checks: &[(i64, Thread)]) -> Vec<Announcement> {
        let mut memory = ThreadMemory::of_a_new_thread(at(checks[0].0));
        let mut announcements = Vec::new();
        for (now, thread) in checks {
            announcements.extend(memory.advance(thread, at(*now)).iter().map(|notice| {
                let duration = notice.work_duration.map(|duration| duration.as_secs());
                (*now, notice.kind, duration)
            }));
        }
        announcements
    }

    #[test]
    fn end_of_a_turn_is_announced_once_unless_it_was_seen_at_once() {
        let silent_end = ended("r1", 5, 58, RunEnd::CompletedSilently);
        let seen_at = |millis| Thread {
            last_seen_at: Some(Timestamp::from_millisecond(millis).unwrap()),
            ..ended("r1", 5, 58, Completed)
        };
        let cases = [
            (
                "turn that ended in front of the user",
                seen_at(58_000),
                vec![],
            ),
            (
                "turn the user left early",
                seen_at(57_999),
                vec![(59, Kind::Finished, Some(53))],
            ),
            (
                "unseen turn",
                ended("r1", 5, 58, Completed),
                vec![(59, Kind::Finished, Some(53))],
            ),
            (
                "failure",
                ended("r1", 5, 58, Failed),
                vec![(59, Kind::Failed, Some(53))],
            ),
            ("silent end", silent_end, vec![]),
        ];
        for (case, ended, announced) in cases {
            let not_reported_yet = Thread {
                last_seen_at: None,
                ..ended.clone()
            };
            let checks = [
                (0, idle()),
                (5, run("r1", 5)),
                (58, not_reported_yet),
                (59, ended.clone()),
                (60, ended),
            ];
            assert_eq!(announcements(&checks), announced, "{case}");
        }
    }

    #[test]
    fn turn_too_short_to_be_caught_running_is_announced() {
        let quick = |id| ended(id, 202, 202, Completed);
        let after_an_old_turn = [(200, ended("r1", 5, 58, Completed)), (203, quick("r2"))];
        let in_a_new_thread = [(203, quick("r1"))];
        let right_after_another = [(202, quick("r1")), (203, quick("r2"))];
        for checks in [
            &after_an_old_turn[..],
            &in_a_new_thread,
            &right_after_another,
        ] {
            assert_eq!(announcements(checks), [(203, Kind::Finished, Some(1))]);
        }
    }

    #[test]
    fn end_that_is_not_news_stays_silent() {
        let old = || ended("r1", 5, 58, Completed);
        let unarchived_thread = [(5000, old()), (5005, old())];
        assert!(announcements(&unarchived_thread).is_empty());
        let queued_message_was_cancelled = [
            (55, run("r1", 5)),
            (60, old()),
            (900, run("r2", 900)),
            (905, old()),
        ];
        assert_eq!(
            announcements(&queued_message_was_cancelled),
            [(60, Kind::Finished, Some(53))]
        );
    }

    #[test]
    fn runs_count_as_one_piece_of_work_until_it_is_announced() {
        let first_runs = || run("r1", 1);
        let first_ended = |how| ended("r1", 1, 600, how);
        let follow_up = |ended_at, how| ended("r2", 601, ended_at, how);
        let cases = [
            (
                "follow-up before the announcement",
                vec![
                    (1, first_runs()),
                    (600, first_ended(Completed)),
                    (601, run("r2", 601)),
                    (614, follow_up(614, Completed)),
                    (615, follow_up(614, Completed)),
                    (616, follow_up(614, Completed)),
                ],
                vec![(615, Kind::Finished, Some(613))],
            ),
            (
                "follow-up that started and ended between checks",
                vec![
                    (1, first_runs()),
                    (600, first_runs()),
                    (605, follow_up(604, Completed)),
                ],
                vec![(605, Kind::Finished, Some(603))],
            ),
            (
                "follow-up that failed between checks, before the announcement",
                vec![
                    (1, first_runs()),
                    (600, first_ended(Completed)),
                    (602, follow_up(602, Failed)),
                    (603, follow_up(602, Failed)),
                ],
                vec![(603, Kind::Failed, Some(601))],
            ),
            (
                "follow-up after the announcement",
                vec![
                    (1, first_runs()),
                    (600, first_ended(Completed)),
                    (601, first_ended(Completed)),
                    (700, run("r2", 601)),
                    (712, follow_up(711, Completed)),
                ],
                vec![
                    (601, Kind::Finished, Some(599)),
                    (712, Kind::Finished, Some(110)),
                ],
            ),
            (
                "failed run retried before the announcement",
                vec![
                    (1, first_runs()),
                    (600, first_ended(Failed)),
                    (601, first_runs()),
                    (610, ended("r1", 1, 609, Completed)),
                ],
                vec![(610, Kind::Finished, Some(608))],
            ),
        ];
        for (case, checks, announced) in cases {
            assert_eq!(announcements(&checks), announced, "{case}");
        }
    }

    #[test]
    fn seeing_a_thread_whose_background_work_still_runs_does_not_count_as_seeing_it_done() {
        let ended_at_100 = |awaits_background_work, last_seen_at: i64| {
            let mut thread = ended("r1", 1, 100, Completed);
            thread.awaits_background_work = awaits_background_work;
            thread.last_seen_at = Some(at(last_seen_at));
            thread
        };
        for (seen_by_the_end, announced) in
            [(150, vec![(205, Kind::Finished, Some(99))]), (204, vec![])]
        {
            let checks = [
                (1, run("r1", 1)),
                (100, ended_at_100(true, 100)),
                (200, ended_at_100(true, 150)),
                (205, ended_at_100(false, seen_by_the_end)),
            ];
            assert_eq!(
                announcements(&checks),
                announced,
                "seen at {seen_by_the_end}"
            );
        }
    }

    #[test]
    fn work_is_timed_from_the_start_of_its_run_unless_the_run_was_retried_in_place() {
        let started_at_1000 = || run("r1", 1000);
        let ended_at = |at, how| ended("r1", 1000, at, how);
        let first_seen_late = [
            (5000, started_at_1000()),
            (5010, ended_at(5010, Completed)),
            (5020, ended_at(5010, Completed)),
        ];
        assert_eq!(
            announcements(&first_seen_late),
            [(5020, Kind::Finished, Some(4010))]
        );
        let retried_long_after_it_failed = [
            (8000, ended_at(1010, Failed)),
            (9000, started_at_1000()),
            (9040, ended_at(9040, Completed)),
            (9050, ended_at(9040, Completed)),
        ];
        assert_eq!(
            announcements(&retried_long_after_it_failed),
            [(9050, Kind::Finished, Some(40))]
        );
    }

    #[test]
    fn question_that_comes_back_into_view_is_not_announced_again() {
        let checks = [
            (0, asks(Some(("q1", 0)), None)),
            (1, asks(Some(("q1", 0)), None)),
            (5, asks(Some(("q2", 4)), None)),
            (10, asks(Some(("q1", 0)), None)),
            (15, asks(None, None)),
            (20, asks(Some(("q1", 0)), None)),
        ];
        assert_eq!(
            announcements(&checks),
            [
                (1, Kind::NeedsInput, None),
                (5, Kind::NeedsInput, None),
                (20, Kind::NeedsInput, None)
            ]
        );
    }

    #[test]
    fn question_waits_for_the_next_report_only_if_the_thread_may_be_open_in_front_of_the_user() {
        let announced_at = |now| vec![(now, Kind::NeedsInput, None)];
        let cases = [
            (
                "last report a minute before",
                940,
                940,
                None,
                announced_at(1001),
            ),
            ("left after a report", 970, 970, None, announced_at(1031)),
            (
                "left after a report that names an earlier time",
                970,
                500,
                None,
                announced_at(1031),
            ),
            (
                "still open at the next report",
                970,
                970,
                Some(1030),
                vec![],
            ),
            ("opened right after", 940, 940, Some(1001), vec![]),
        ];
        for (case, report_at, seen_at, seen_again_at, announced) in cases {
            let question_at = |now| {
                let seen_again_at = seen_again_at.filter(|seen_again_at| now >= *seen_again_at);
                let last_seen_at = Some(seen_again_at.unwrap_or(seen_at));
                (now, asks(Some(("q1", 1000)), last_seen_at))
            };
            let mut checks = vec![
                (report_at - 1, asks(None, None)),
                (report_at, asks(None, Some(seen_at))),
            ];
            checks.extend([1000, 1001, 1030, 1031, 1032].map(question_at));
            assert_eq!(announcements(&checks), announced, "{case}");
        }
    }

    #[test]
    fn what_is_there_at_the_first_read_is_never_announced_but_what_comes_later_is() {
        let watched = |thread_id: &str, thread: Thread| Thread {
            thread_id: thread_id.into(),
            ..thread
        };
        let mut threads = vec![
            watched("asked", asks(Some(("q1", 1000)), None)),
            watched("ended", ended("r1", 900, 1000, Completed)),
            watched("running", run("r1", 900)),
        ];
        let mut watch = Watch::default();
        for now in [1000, 1005, 1100] {
            assert!(watch.check(&threads, at(now)).is_empty(), "at {now}");
        }
        threads[2] = watched("running", ended("r1", 900, 1104, Completed));
        threads.push(watched("new", asks(Some(("q1", 1100)), None)));
        let announced: Vec<_> = watch
            .check(&threads, at(1105))
            .into_iter()
            .map(|(notice, watched)| (notice.kind, watched.thread_id.as_str()))
            .collect();
        assert_eq!(
            announced,
            [(Kind::Finished, "running"), (Kind::NeedsInput, "new")]
        );
    }

    #[test]
    fn next_check_is_due_when_the_first_held_notice_is() {
        let mut watch = Watch::default();
        let mut held_until = |now, threads: &[Thread]| {
            let notices = watch.check(threads, at(now)).len();
            (notices, watch.held_until())
        };
        let asking = |last_seen_at| Thread {
            thread_id: "asking".into(),
            ..asks(Some(("question", 58)), Some(last_seen_at))
        };
        assert_eq!(held_until(10, &[run("r1", 5)]), (0, None));

        let just_ended = ended("r1", 5, 58, Completed);
        assert_eq!(
            held_until(58, &[asking(50), just_ended.clone()]),
            (0, Some(at(59)))
        );
        assert_eq!(
            held_until(59, &[asking(50), just_ended.clone()]),
            (1, Some(at(119)))
        );
        assert_eq!(held_until(60, &[just_ended]), (0, None));
    }
}
