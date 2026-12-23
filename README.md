# Beller

Push notifications from [T3 Code](https://t3.codes) on your iPhone, without a T3 Connect account.

> **Beller is unofficial.** It is not affiliated with, endorsed by, or maintained by T3 Tools, Inc. T3 Code and T3 Connect are trademarks of T3 Tools, Inc.

It runs on the same computer as T3 Code and sends an alert when a thread:

- ❓ needs your input
- ✅ finishes
- ❌ fails

Tapping an alert opens the thread in the T3 Code app. You get no alert for a thread you are already looking at, and once you read a thread, its alert disappears from the phone. A small app on the phone lists your unread threads and the last 200 alerts.

## What you need

- An iPhone or iPad with iOS 18.4 or later, and the T3 Code app on it, connected to your computer.
- T3 Code running on Linux or WSL with systemd.
- [Tailscale](https://tailscale.com) on the computer and the phone, with HTTPS certificates turned on (admin console → DNS → HTTPS Certificates).
- Rust (`rustup`) and a C compiler (`build-essential` on Ubuntu).

## Set up

1. Build, install and start it. Do this again after changing the code.
   ```sh
   ./install.sh
   ```
2. Let your phone reach it. Run this where Tailscale is installed; with WSL, that is usually Windows.
   ```sh
   tailscale serve --bg --https=8443 http://127.0.0.1:8787
   tailscale serve status
   ```
   The second command shows the address, such as `https://my-pc.tail1234.ts.net:8443`.
3. Open that address in Safari on the iPhone, tap Share, then **Add to Home Screen**. Keep **Open as Web App** on.
4. Open the app from its new icon and tap **Turn on alerts**. To try it, choose **Send a test alert** in the **•••** menu.

## Settings

Alerts arrive without sound between 22:00 and 07:00. You can change these hours, and the port, in `~/.config/beller/config.toml`. Then restart it:

```sh
systemctl --user restart beller
```

## If something is wrong

```sh
~/.local/bin/beller check
journalctl --user -u beller -f
```

The first command checks the settings, the phones and T3 Code's data. The second shows the log.

Beller reads T3 Code's database, which can change with any update. If it can no longer read it, you get one alert that says why, and thread alerts pause until it works again.

## Good to know

- The computer must be on. What happens while Beller is stopped is not announced later.
- Alerts reach the phone through Apple, so they arrive without Tailscale. Opening the app needs Tailscale.
- Alerts contain the project, the thread title and how long the work ran, but no conversation text.
- After you read a thread, its alert disappears and the number on the icon changes, usually within a minute. For this the phone must reach the computer over Tailscale. If it can't, alerts still arrive, but read ones may stay until the next alert arrives or you open the app.
- iOS doesn't offer this to web apps. Beller renews the phone's subscription each time, so that iOS doesn't end it. An update of iOS could break that. If the phone asks you to open Beller, or alerts stop, open the app.
- The app opens from a copy on the phone. After an update of Beller, the new version of the app shows the second time you open it.
- Any device in your Tailscale network that can reach the app can see the list and turn on alerts.
- Keep `~/.local/state/beller/phones.json` private. Whoever has it can send alerts to your phone. If it leaks, delete it, restart Beller, and add the app to the Home Screen again.

## Development

Run the tests with `cargo test`. The code has no comments: names carry the meaning, and [GLOSSARY.md](GLOSSARY.md) defines them.

## License

[MIT](LICENSE)
