# Glossary

| Name | Meaning |
| --- | --- |
| Active run | The newest visible run that is preparing, starting, running or waiting. |
| Advance | One step of the rules for one thread: memory and the thread's current state in, new memory and notices out. |
| Agent session | The provider's side of a thread, where T3 Code stores the agent's background tasks. |
| Alert | A push notification about a thread: what happened, the project, the thread title and how long the work ran. The app lists it as unread until the thread is seen, then in the history. |
| Alert about the notifier | An alert about the notifier itself, such as the read-failure alert. The app lists it only in the history. |
| Alert record | The one list of alerts, each marked read or unread, and the last alert number. It is saved, so it stays right after a restart. |
| App | The page the phone opens over Tailscale and adds to its Home Screen. It lists the unread alerts and the history, and turns alerts on or off. |
| Approval | A pending request for permission, such as running a command or changing a file. |
| Background task | Work an agent left running after its run ended: a command, a monitor, a subagent or another task. |
| Background work | The run completed, but the agent still waits on an awaited task, a working subagent or tool, or the checks of a watched pull request. The thread is not done yet. |
| Badge | The number on the app's icon: how many threads are unread. It changes when an alert or a hidden push arrives or the app opens. |
| Baseline read | The first successful read after a start or after an outage. It records what exists and announces nothing. |
| Card | A secret prompt or sign-in link shown in the thread. A secret card asks while its run is active; a sign-in link asks until a later run completes or the user writes again. |
| Check | One pass of the loop: read the database, apply the rules, queue new alerts and mark read ones. It runs every second. |
| Child user request | What a subagent or side chat needs from the user. A subagent's plain questions go to the agent that started it, so they do not count. |
| Commit mark | What changes with every commit to T3 Code's database: the header of its WAL index, which SQLite itself compares, and which files it belongs to. It is taken before a read, while no connection is open. While it stays the same, the last reading is used again. Without a WAL there is no mark, and every check reads. |
| Completed silently | The run completed with nothing to announce: the user stopped it, or it was a scheduled check that said nothing. |
| Contract | What the notifier relies on in T3 Code's database: the tables and columns it reads, the fields that must be there and their types, the values it knows, and the rows that belong together. |
| Contract violation | Data that no longer matches the contract. The read fails with a short reason instead of guessing. |
| Current run | The active run if there is one, otherwise the presented run. Its status is the thread's status. |
| Default settings | The settings file written the first time the program runs, with its explanations for the user. A setting missing from the user's file is taken from it. |
| Delivery | One alert on its way to one phone. Deliveries wait in the outbox, oldest first, and are sent on a thread of their own, so a slow answer from Apple does not hold up the checks. |
| Handled end | The end of the latest run that was announced, seen or left out. Only a run that ended later is news. |
| Handled request | A user request that was announced, or seen before it had to be. It is not announced again while it is pending. |
| Happened at | When the thing a notice tells about took place. The thread is read once it was last seen at or after this time. |
| Held work | Ended work that is not announced yet because of background work. Seeing the thread during that time does not count as seeing it done. |
| Hidden push | A push that shows nothing. It tells the worker which alerts to close and how many are unread. iOS ends a subscription at its third hidden push, so sending one takes a permit. It never waits in the outbox: it is made when no alert waits there and read alerts are still on the phones. Apple never keeps it for an offline phone, because it would take the place of an alert. |
| History | The last 200 alerts, including those about the notifier. The unread alerts are the ones in it still marked unread, and those are never dropped. |
| Idle | The status of a thread that has no run at all. |
| Idle compaction | A run T3 Code starts by itself to shrink a long conversation. It is not the user's work. |
| Kind | What a notice says: needs input, finished or failed. |
| Known values | The values of a fixed list the notifier was written for, such as the run statuses. Any other value is a contract violation, except an unknown name. |
| Last seen | The latest time the user had a thread open in T3 Code, on any device: its last visit or its last opening, whichever is later. |
| Notice | The decision to tell the user something about a thread. |
| Notifier | Beller's program on the computer, as opposed to the app on the phone. |
| Outbox | The in-memory queue of deliveries. A delivery is dropped when its thread is read, its phone is forgotten, or after six hours undelivered. |
| Permit | The right to send one hidden push to a ready phone. Taking it is saved first, and sending uses it up. It is given back only when the push surely never left. |
| Phone | A device that turned alerts on: its current subscription and the address of the app on it. It stays the same phone when its subscription is renewed. |
| Phone gone | Apple answered that a subscription no longer takes alerts. It is forgotten, and so is the phone unless it has a newer one. |
| Presented run | The newest visible run, leaving out a queued message being held and a run cancelled before it started. |
| Provider-native subagent | A subagent the provider runs inside its own session. It never asks the user anything through T3 Code. |
| Question | A pending request in which the agent asked the user something. |
| Quiet hours | The local hours in which alerts arrive without sound. |
| Read health | Whether reads are failing, since when, and whether the user has been told. |
| Read-failure alert | The alert sent once when reads have failed for 30 seconds. Thread alerts pause, and the app shows the reason. |
| Ready phone | A phone whose current subscription has had no hidden push yet. |
| Recovery alert | The alert sent once when reads work again after a read-failure alert. |
| Refused | Apple rejected the alert and would again. The delivery is dropped. |
| Renewal | The worker ends the phone's subscription and makes a new one, on which iOS has counted no hidden push yet. The PC then replaces the old one. It happens after a hidden push, and when the app opens on a phone that is not ready. |
| Renewal wait | How long new alerts for a phone wait for its renewal to end, because an alert for the old subscription would be lost. |
| Replaces undelivered | What makes a newer push replace one Apple still holds for an offline phone: the thread for an alert, sent as a short hash. |
| Report | T3 Code telling its server that a thread is open in front of the user. It comes at once when a run ends, otherwise at most once a minute. |
| Retry later | Apple could not be reached or asked to slow down. The delivery stays in the outbox, and the pause starts when the failure is known. |
| Run | One turn of work in a thread, started by a message. A thread has a list of runs. |
| Run end | How a run ended: completed, completed silently, failed, or stopped by the user (interrupted, cancelled or rolled back). |
| Run state | What the rules need to know about a run: it is underway, or it ended in one of the run ends at a known time. |
| Run status | T3 Code's word for where a run is: preparing, queued, starting, running, waiting, completed, failed, interrupted, cancelled or rolled back. |
| Runtime request | Something an agent asks T3 Code for while it runs. Pending ones wait on a person, except a refresh of sign-in credentials. |
| Saved value | Something kept in memory and in a file. It can only be changed in a way that also writes the file. |
| Shell | The files the app needs to open. The phone keeps a copy, opens the app from it at once and then replaces the whole copy in the background. |
| Side chat | A chat opened beside a thread. Like a subagent, it has no notifications of its own. |
| Signing keys | The key pair this machine signs its requests to Apple with. Phones accept alerts only from the public key they subscribed with. |
| Subscription | What a phone gets when alerts are turned on: Apple's address for it, and new encryption keys. |
| T3 subagent | A thread an agent started through T3 Code to do part of its work. |
| Tag | The alert's number on the phone. When an alert arrives or the app opens, the phone closes alerts whose tag is not in the unread list, unless they are newer than the list. Test alerts and alerts about the notifier have a word instead of a number and are never closed this way. |
| Test alert | An alert sent by the app's button. It leaves the other alerts and the badge alone. |
| Thread | One conversation with an agent in T3 Code. |
| Thread family | A top-level thread together with every subagent and side chat below it. |
| Thread memory | What the notifier remembers about a thread between checks: its run, the requests already handled, and when its work began and ended. |
| Top-level thread | A thread a person started. Forks are top-level too. |
| Turn item | One entry in a thread's timeline, such as a message, a command, a tool call, a subagent or a card. |
| Unknown name | A type of turn item or kind of background task the notifier does not know. T3 Code adds these with new features, so it gives a warning and not a contract violation. |
| Unread | The thread has not been seen since the thing its alert tells about. |
| Unread list | The numbers of the alerts still unread and the number of the newest alert so far, sent with every alert so the phone can close the others and set the badge. |
| User request | What a watched thread waits on the user for: an approval, a question, a card or a user-only task, its own or one from its family. |
| User-only task | A background task only a person can move on, such as a sign-in. It counts once the thread's run rests. |
| Verified database version | The version of T3 Code's database the notifier was last checked against. Reported, never enforced. |
| Visible run | Any run except T3 Code's own idle compaction. A compaction that failed is visible. |
| Watch | The memories of all threads. Without them, after a start or an outage, the next read is the baseline read. |
| Watched thread | A top-level thread that is not deleted or archived, in a live project. |
| Work | One or more runs counted as a single piece of work, because each began before the previous end was announced. |
| Worker | The script the phone wakes when a push arrives, even when the app is closed. |
| Workflow step | A thread that is one step of a workflow run. Not watched. |
