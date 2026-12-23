mod address;
mod alerts;
mod config;
mod contract;
mod engine;
mod phones;
mod push;
mod saved;
mod server;
mod t3;

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use jiff::{SignedDuration, Timestamp};

use alerts::{Alerts, PushService, Record, Terminal, ToPhones};
use config::Config;
use engine::{Run, RunEnd, RunState, Thread, Watch};
use phones::Phones;
use saved::Saved;
use server::App;
use t3::{Reading, T3Database, VERIFIED_DATABASE_VERSION};

const CHECK_INTERVAL: Duration = Duration::from_secs(1);
const READ_FAILURE_ALERT_AFTER: SignedDuration = SignedDuration::from_secs(30);
const APP_ANSWER_TIMEOUT: Duration = Duration::from_secs(2);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["run"] => run(),
        ["run", "--dry-run"] => dry_run(),
        ["check"] => print_check_report(),
        [] | ["help" | "--help" | "-h", ..] => {
            print!("{HELP}");
            Ok(())
        }
        _ => Err(anyhow::anyhow!(
            "unknown command or option; see `beller help`"
        )),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

const HELP: &str = "\
Sends a push notification to your iPhone when a T3 Code thread needs input, finishes or fails.

USAGE
  beller <command>

COMMANDS
  run              Serve the phone app, watch T3 Code and send alerts.
  run --dry-run    Print alerts instead of sending them. The phone app is not served.
  check            Check the settings, the phones and that T3 Code's data is readable.
  help             Show this text.
";

enum ReadHealth {
    Good,
    FailingSince(Timestamp),
    Reported { problem: String },
}

impl ReadHealth {
    fn report_is_due_after_failed_read(&mut self, now: Timestamp) -> bool {
        match self {
            ReadHealth::Good => {
                *self = ReadHealth::FailingSince(now);
                false
            }
            ReadHealth::FailingSince(since) => {
                now.duration_since(*since) >= READ_FAILURE_ALERT_AFTER
            }
            ReadHealth::Reported { .. } => false,
        }
    }

    fn problem(&self) -> Option<&str> {
        match self {
            ReadHealth::Reported { problem } => Some(problem),
            ReadHealth::Good | ReadHealth::FailingSince(_) => None,
        }
    }
}

fn read_failure_alert(reason: &str, database_version: Option<i64>) -> (String, String) {
    let version = match database_version {
        Some(version) if version != VERIFIED_DATABASE_VERSION => format!(
            "T3 Code's database is now version {version}; this notifier was checked against {VERIFIED_DATABASE_VERSION}, so an update to T3 Code is the likely cause."
        ),
        Some(version) => format!("T3 Code's database version is unchanged ({version})."),
        None => "T3 Code's database version could not be read.".to_owned(),
    };
    (
        "⚠️ Beller cannot read T3 Code".to_owned(),
        format!("Alerts are paused. {reason}\n{version}"),
    )
}

fn unknown_name_warning(name: &str) -> String {
    format!(
        "T3 Code stores a {name}, which this version does not know. Alerts keep working, but one about it may be missing or early."
    )
}

const READ_RECOVERED_TITLE: &str = "✅ Beller can read T3 Code again";
const READ_RECOVERED_BODY: &str =
    "Alerts are back on. Anything that happened in between was not announced.";

fn run() -> Result<()> {
    let config = Config::load()?;
    let phones = Phones::load_or_create(config::phones_path())?;
    let to_phones = ToPhones::new(phones, config.quiet_hours)?;
    let alerts = Alerts::new(to_phones.clone(), saved_alerts(), Timestamp::now());
    let alerts = Arc::new(alerts);
    let app = Arc::new(App {
        to_phones,
        alerts: Arc::clone(&alerts),
        board: Default::default(),
    });
    app.publish(alerts.record(), None);
    server::start(config.port, Arc::clone(&app))?;
    eprintln!(
        "the phone app is served at http://127.0.0.1:{}",
        config.port
    );
    watch_threads(alerts, Some(&app))
}

fn saved_alerts() -> Saved<Record> {
    let file = config::alerts_path();
    let saved = Saved::load(file.clone()).unwrap_or_else(|error| {
        eprintln!("starting with no alerts: {error:#}");
        None
    });
    saved.unwrap_or_else(|| Saved::not_yet_on_disk(Record::default(), file))
}

fn dry_run() -> Result<()> {
    eprintln!("dry run: nothing is sent");
    let nothing_saved = Saved::only_in_memory(Record::default());
    let alerts = Alerts::new(Terminal, nothing_saved, Timestamp::now());
    watch_threads(Arc::new(alerts), None)
}

fn watch_threads<Service: PushService + Send + Sync + 'static>(
    alerts: Arc<Alerts<Service>>,
    app: Option<&App>,
) -> Result<()> {
    let delivering = Arc::clone(&alerts);
    let delivery = thread::spawn(move || delivering.keep_delivering());
    let mut t3 = T3Database::new();
    eprintln!("watching {}", t3.path().display());

    let mut watch = Watch::default();
    let mut read_health = ReadHealth::Good;
    let mut last_logged_read_error = String::new();
    let mut logged_unknown_names = BTreeSet::new();

    loop {
        let check_started = Instant::now();
        let now = Timestamp::now();
        let mut held_until = None;

        match t3.read() {
            Ok(Reading {
                threads,
                unknown_names,
            }) => {
                if read_health.problem().is_some() {
                    eprintln!("T3 Code's data is readable again");
                    alerts.queue_alert_about_the_notifier(
                        READ_RECOVERED_TITLE.to_owned(),
                        READ_RECOVERED_BODY.to_owned(),
                        now,
                    );
                    watch = Watch::default();
                }
                read_health = ReadHealth::Good;
                last_logged_read_error.clear();
                for name in unknown_names {
                    if !logged_unknown_names.contains(name) {
                        eprintln!("{}", unknown_name_warning(name));
                        logged_unknown_names.insert(name.clone());
                    }
                }
                for (notice, thread) in watch.check(threads, now) {
                    eprintln!("{:?}: {} / {}", notice.kind, thread.project, thread.title);
                    alerts.queue_notice(&notice, thread, now);
                }
                alerts.mark_seen_threads_as_read(threads);
                alerts.close_read_alerts_on_phones(now);
                held_until = watch.held_until();
            }
            Err(error) => {
                let reason = format!("{error:#}");
                if reason != last_logged_read_error {
                    eprintln!("cannot read T3 Code's data: {reason}");
                    last_logged_read_error.clone_from(&reason);
                }
                if read_health.report_is_due_after_failed_read(now) {
                    let (title, problem) = read_failure_alert(&reason, t3.version());
                    alerts.queue_alert_about_the_notifier(title, problem.clone(), now);
                    read_health = ReadHealth::Reported { problem };
                }
            }
        }

        if let Some(app) = app {
            app.publish(alerts.record(), read_health.problem().map(str::to_owned));
        }
        ensure!(!delivery.is_finished(), "alerts are no longer delivered");
        let time_to_next_check = CHECK_INTERVAL.saturating_sub(check_started.elapsed());
        thread::sleep(match held_until {
            Some(held_until) => time_to_next_check.min(time_until(held_until)),
            None => time_to_next_check,
        });
    }
}

fn time_until(moment: Timestamp) -> Duration {
    let time = moment.duration_since(Timestamp::now());
    Duration::try_from(time).unwrap_or_default()
}

fn app_answers(port: u16) -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&address, APP_ANSWER_TIMEOUT).is_ok()
}

fn state_in_plain_words(run: &Run) -> &'static str {
    match run.state {
        RunState::Underway => "working",
        RunState::Ended { how, .. } => match how {
            RunEnd::Completed | RunEnd::CompletedSilently => "finished",
            RunEnd::Failed => "failed",
            RunEnd::StoppedByTheUser => "stopped",
        },
    }
}

fn print_check_report() -> Result<()> {
    println!("Settings:  {}", config::config_path().display());
    let config = Config::load()?;
    let answers = if app_answers(config.port) {
        "running"
    } else {
        "not running"
    };
    println!("App:       http://127.0.0.1:{} ({answers})", config.port);
    match Phones::load(config::phones_path()) {
        Ok(Some(phones)) if !phones.all().is_empty() => {
            println!(
                "Phones:    {} take alerts, {} can close read ones by themselves",
                phones.all().len(),
                phones.ready_for_hidden_push().len()
            )
        }
        Ok(_) => println!("Phones:    none yet; open the app on your iPhone to turn alerts on"),
        Err(error) => println!("Phones:    {error:#}"),
    }
    let mut t3 = T3Database::new();
    println!("Database:  {}", t3.path().display());
    match t3.version() {
        Some(version) => {
            println!("Version:   {version} (checked against {VERIFIED_DATABASE_VERSION})")
        }
        None => println!("Version:   unreadable"),
    }
    let Reading {
        threads,
        unknown_names,
    } = t3.read().context("T3 Code's data cannot be read")?;
    println!("Data:      readable, {} threads watched", threads.len());
    for name in unknown_names {
        println!("Warning:   {}", unknown_name_warning(name));
    }

    for threads_of_a_project in threads.chunk_by(|one, next| one.project == next.project) {
        println!("\n{}", threads_of_a_project[0].project);
        threads_of_a_project.iter().for_each(print_thread);
    }
    Ok(())
}

fn print_thread(thread: &Thread) {
    let status = if thread.pending_user_request.is_some() {
        "needs input"
    } else if thread.awaits_background_work {
        "background"
    } else {
        thread.run.as_ref().map_or("idle", state_in_plain_words)
    };
    println!("  {status:<12} {}", thread.title);
}
