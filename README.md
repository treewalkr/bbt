# bbt

A local inbox for a private torrent tracker (set `TRACKER_BASE_URL` in `.env`). It syncs the newest uploads into
SQLite so you can sort each torrent once (Viewed, View later, Download later,
Downloaded) instead of browsing the same pages every day.

## Run

1. Copy `.env.example` to `.env` and fill in your username and password.
2. `cargo run --release -p bbt-server -- serve`
3. Open http://localhost:24781

The server only listens on the loopback addresses (127.0.0.1 and ::1).

### With Docker

1. Copy `.env.example` to `.env` and fill it in.
2. `docker compose up -d --build`
3. Open http://localhost:24781

The database lives in `./data/bbt.db`. The port is published on the loopback
addresses only, so other machines can't reach it. `docker compose logs -f` shows the
log; `docker compose down` stops it. To run without Docker against the same database,
set `BBT_DB=data/bbt.db` in `.env`.

### Under another name

bbt answers to `localhost` and to plain IP addresses. If you open it by another name, such as a Tailscale name, put that in `.env`, for example `BBT_HOSTS=mac.example.ts.net`, and start bbt again. Any other name is refused, and so are requests sent by other sites' pages: a web site open in your browser can reach this computer too, and must not be able to read your lists or start anything.

### On your phone

Open bbt in Safari (iPhone) or Chrome (Android) and choose **Add to Home Screen**. It gets its own icon and opens full screen, without the browser bar.

## Keys

`j`/`k` move, `1`–`4` sort, `0` back to New, `Shift 1` mark the day's new torrents viewed (press twice above 20),
`Enter` or `l` (or a second click) details, `u` undo (again and again, up to 50 changes back), `/` search, `?` all shortcuts.
Drag over the list or the posters to select every torrent the box touches, and the keys and buttons then apply to all of them: `Shift` adds to the selection, `⌘` or `Ctrl` adds or takes out, `Esc` clears it. By touch, press and hold a torrent to select it, then tap others.
To change a key, press `?` and click it; Reset to defaults puts them all back.

`s` (or **Swipe** in the toolbar) shows new torrents one card at a time: `←` or swipe left passes (Viewed),
`↑` saves for later (View later), `→` keeps (Download later). `Space` flips screenshots, `Enter` shows one full size.
Screenshots for the card you are on and the next 2 load through the usual 3-second tracker pacing, one card at a time; change how many cards load ahead (0–5) in Settings.
Screenshots come from the description and from links in the ScreenShot row and the description's text links: for a link to an image host's page, bbt reads the picture the page names for link previews (`og:image`) and skips the page's banners and ads. Only public hosts are read, never the tracker or your own network.

Seeding, leeching and snatched counts come from the last list page that showed the torrent. Background refreshing (below) keeps New and Most seeded within about 4 hours; counts older than 5 hours are dimmed, with their age on hover.
The first time a torrent's details load, its counts are updated from that page at no extra cost. **Refresh** next to Counts updated reads the page again: one tracker request, at most once a minute per torrent.

The same release is often uploaded twice under different titles. bbt reads the release code (like `MIDA-859`) from each title: a tag such as **Other upload viewed** marks the second one, and details list the other uploads with a link to see them all together.
Details also show the torrent's sorting history: every mark change, newest first.
When New is empty, **All caught up** shows a calendar of the last 12 weeks: each square is a day, darker the more torrents you sorted, with your current day streak.

## Disks

bbt can keep a catalog of the torrents you have: which drive each is on, in which folder, and whether its files are really there. It cannot look at your disks itself (in Docker it sees none), so a second command does the looking, on the Mac that runs Transmission:

```
cargo run --release -p bbt-server -- scan
```

`scan` reads Transmission's own records (Transmission need not be running) and checks that each torrent's files are where Transmission says, at their full size. The records also say, file by file, what Transmission has finished downloading and checking, so bbt knows an unfinished file from a whole one even on a drive that is unplugged. It writes nothing to any disk and asks the tracker nothing. It then tells bbt, at `http://localhost:24781` unless `--server` says otherwise. `--dry-run` prints what it found and sends nothing; `--client-dir` names Transmission's folder if it is not in the usual place. Run it again whenever torrents or drives change, or set up [a button](#start-the-helper-with-a-button) for it.

What bbt keeps:

- a copy of every `.torrent` file, in `torrents/` next to the database, including the ones you download through bbt. Transmission deletes its copy when you remove a torrent; bbt's stays, with the torrent's last known place.
- each drive by where it is mounted (`/Volumes/Name`), with its format and free room. A drive that is unplugged during a scan keeps what bbt last knew about it.

The **Disks** page (the drive button in the sidebar) lists the drives, lets you search every torrent for where it is and [move it](#move-torrents), and shows big files held by more than one torrent. **Identical** means the torrents' own checksums agree; **Same size** means only the size matches. Two files of one size whose checksums disagree are two files, and are not listed. Files you deselected in Transmission are never counted, and neither are files Transmission has not finished: a file still downloading is not a copy you have.

In the lists, a tag such as **On Archive** marks a torrent you have, and **Same release on Archive** one whose release you have from another upload; details give the folder. bbt ties a catalog entry to a torrent in its lists for sure when you downloaded it through bbt, and otherwise by its name, by when you marked it Downloaded, or by its release code, always with a matching size.

**Clear scan results** on the Disks page makes bbt forget all of that: the drives, where torrents are, and every torrent it knows only from a scan. It touches no file on your disks and nothing in Transmission. The kept `.torrent` files, your marks and torrents downloaded through bbt stay. The next scan fills the page again, and the helper (`agent`) scans each time it starts. The button is greyed out while there is nothing to clear.

### Move torrents

Under **Your torrents** on the Disks page, tick torrents, choose a drive and a folder, and press **Review**. Whole torrents move, not single files: Transmission keeps one place per torrent. It needs the helper running (`agent`, see [Use my copy](#use-my-copy)) and Transmission answering. One torrent after another:

1. The helper copies it to a folder of its own beside where it will go, while Transmission keeps seeding the original. What is left of files you deselected goes along.
2. It reads the copy back from the drive and compares every byte with the original.
3. The copy takes its place, and Transmission is told. A paused torrent stays paused.
4. The original is deleted, or put in the Trash if you ticked that in the review. This waits until Transmission has written the new place in its own records, which it does every 6 minutes: killed before that, it would come back looking for the original. The next torrent doesn't wait.

Between two folders of one drive nothing is copied; Transmission renames the files.

bbt never replaces a file. If anything is already there under a torrent's names, that torrent stays where it is. So does one that is unfinished, that has files missing, that is on a drive this Mac can't write to, or that shares its very files with another torrent. **Stop now** gives up the copy in hand and removes it; **Stop after this one** finishes it first.

Worth knowing:

- A torrent whose files share their space with another's (Use my copy, Share the space) takes its full size on the new drive, and frees nothing where it was for as long as the other stays there.
- If a drive is unplugged during a copy, the original is untouched. The half-made copy, a hidden folder named `.bbt-move-…`, is removed the next time bbt copies something to that folder.
- If bbt or its helper is stopped after step 3 and before step 4, the torrent seeds from the new place and the original stays on disk. Remove it yourself.
- `scan` also lists connected drives that hold no torrent yet, so you can move to an empty one.

### Held twice

On the Disks page you can free the room a second copy takes. It needs the helper running (`agent`, see [Use my copy](#use-my-copy)) and Transmission answering; without them bbt shows the list and changes nothing. For each file you choose one of:

- **Share the space**, when every copy is on one APFS drive. The copies become names for one file (an APFS clone). Nothing is removed and every torrent keeps seeding.
- **Keep copy 1**, **Keep on Archive** and the like, everywhere else: exFAT can't share one file between two names, so one copy stays and the others go. On one drive bbt suggests keeping the copy you have had longest. Across two drives it suggests nothing: which drive keeps the file is yours to say.
- **Leave both**.

Nothing happens before **Review** and its confirmation, which lists every copy that goes. Copies go to the Trash of their own drive unless you tick **Delete for good** there. Then, one copy after another:

1. The helper reads both files from start to end and compares every byte. If they differ, both are left alone, and bbt never lists the two as one file again.
2. Before a copy is removed, Transmission is told. A torrent that holds other files stops asking for this one and keeps seeding the rest. A torrent that held nothing else leaves Transmission; bbt keeps its `.torrent` file.
3. The helper moves the copy to the Trash, or deletes it, and removes folders that leaves empty. If that fails, Transmission is put back as it was; a torrent that had left comes back paused, for you to start.

You can close the page meanwhile, and **Stop after this one** ends a run early.

The helper's rule is short: it removes or replaces a file only when, in the same run, it read that file in full and found it identical to another file that is still there, unchanged. It finds both files through Transmission's own records, never from a path it is sent.

Worth knowing:

- Room in the Trash comes back when you empty the Trash with that drive connected.
- A drive that is not connected, or that this Mac can only read (NTFS), can't have its copies compared or removed; bbt says so and offers nothing for those files.
- Don't have Transmission verify a torrent that kept other files after one was removed. The files next to the removed one share a piece with it, so they would show as incomplete, and Transmission would fetch those pieces again; on exFAT that brings the removed file back at its full size, mostly empty.
- Transmission writes "not wanted" to its own records only some minutes after it is told. Until it has, bbt asks it every minute and tells it again if it was restarted in between and forgot. For those minutes, selecting the removed file again in Transmission gets undone.
- If Transmission has a file open when its space is shared, the old copy's room is given back when Transmission closes the file, at the latest when it quits.

## Download check

**Download** gets the torrent's `.torrent` file and compares it with the catalog before anything reaches Transmission. With nothing in common it goes straight on, as before. When you already have part of it, bbt stops and asks, in the details beside the list:

- **Identical**: a file whose checksums match one in a torrent you have. **Same size**: only the size matches, which is nearly always the same file but is not proved. For each you choose **Skip** or **Download**, or **Use my copy** where that is possible (see below); nothing is sent until you press **Send to Transmission**.
- Files that are new to you can be ticked off one by one, and the smaller extras all at once.
- The same release from another upload, or the very torrent already in Transmission, is named too.
- The footer says how much it downloads and how that sits against the free room in Transmission's download folder.

A copy counts only if the last scan saw it: you chose the file, Transmission had finished it, and it was not missing. Run `scan` again after big changes. A copy whose torrent has since left Transmission is shown, but bbt suggests downloading, because nothing has looked at that copy since.

bbt keeps the `.torrent` file it checked, so **Not now** costs nothing: checking again asks the tracker nothing.

Leaving files out needs Transmission's remote access (Transmission › Settings › Remote), which bbt reaches at `TRANSMISSION_RPC_URL`. With Docker, `compose.yaml` points it at Transmission on the same computer, and bbt gives the host name `localhost`, which Transmission accepts without further setup. Run without Docker, set `TRANSMISSION_RPC_URL=http://localhost:9091/transmission/rpc` in `.env`. If Transmission asks for a login, add `TRANSMISSION_RPC_USERNAME` and `TRANSMISSION_RPC_PASSWORD`. Whether a torrent starts at once stays Transmission's own setting.

When Transmission isn't answering, or the address is `off`, bbt saves the `.torrent` file through the browser instead, for Transmission's watch folder. That way every file downloads, so the check still shows what you have but can't leave anything out.

### Use my copy

**Use my copy** seeds the new torrent from the file you already have: nothing is downloaded, and no second copy is made. bbt gives your file a second name, in the new torrent's folder, that shares the same space on disk (an APFS clone). The space is given up only when both names are gone, and if either is ever written to, the two part ways quietly, so Transmission can check the file, and even overwrite it, without touching the copy you had.

The server can't reach your disks, so this is done by a helper that runs beside Transmission:

    cargo run --release -p bbt-server -- agent

It scans once, as `scan` does, then stays and waits for work from bbt (`--server` and `--client-dir` as for `scan`). It asks bbt; nothing new listens on your Mac. Before it touches anything it looks the file up in Transmission's own records, takes it only if Transmission has finished it, and for Use my copy never replaces a file that is already there. The same helper [moves torrents](#move-torrents) and frees the room of files [held twice](#held-twice).

#### Start the helper with a button

A web page can't start a program on your Mac, so this is set up once, in bbt's folder, with bbt running:

    cargo run --release -p bbt-server -- agent --install

From then on the Disks page and the download check have a button that starts the helper, and with it a scan. Once the helper is there, **Scan my disks** has it scan again. It stays until you log out, and is not started when you log in.

Setting it up starts nothing and looks at no disk. It writes `~/Library/LaunchAgents/bbt.helper.plist`, which has macOS watch `helper/ask`, a folder next to the database. The button makes bbt leave a file there, and macOS then runs the command above without `--install`. bbt can only ask for the start: what is run is in that file on your Mac. The helper is built first if bbt has changed, so the first start after an update takes a minute or two. What it says goes to `helper/helper.log`; if it stops before it is ready, the page shows the last lines. macOS may ask once whether it may read a removable drive.

Run it again if you move bbt's folder. `--data` names the folder of the database if bbt can't find it, and `--server` and `--client-dir` are passed on to the helper. `agent --uninstall` takes it all back, and stops a helper that was started this way.

#### What it needs, and what happens

**Use my copy** shows when the copy is in a torrent Transmission still has, the last scan found it, it sits on the drive Transmission downloads to, and that drive is APFS. A copy on an external exFAT or NTFS drive can only be skipped or downloaded again. bbt suggests Use my copy for an Identical file. For a Same size file you can choose it yourself: it is the way to find out.

What happens when you send:

1. Transmission gets the torrent paused, and bbt asks it where each file goes.
2. The helper puts your copy there. Padding after the file is filled in with zeros, so the file's last piece checks out too.
3. Transmission checks the files. A file with no padding after it can lack the piece it shares with the next file; Transmission downloads that one piece.
4. If your Transmission starts torrents as they are added, bbt starts this one once every copy has checked out. A Same size copy that turns out to be another file leaves the torrent paused, so nothing you didn't ask for is downloaded; remove it in Transmission with its data, which only removes the second name.

If a copy can't be put in place, the torrent stays paused in Transmission and bbt says which file and why. On the Disks page, a file put in place this way is not counted as held twice.

## Sync limits

Sync never crawls the archive. Each run:

- reads at most 12 list pages (about one day of uploads), 3 seconds apart
- stops at the previous sync minus 1 hour (1 day back on the first run)
- refuses to run again within 10 minutes
- stops on anything unexpected (login loop, empty or unrecognised page)

Details pages are fetched only when you open a torrent or download it.

Every tracker request goes through one client, 3 seconds after the request before it. A
download is the exception: its own requests (the details page, the download link, the
file after the tracker's countdown) go half a second after the request before them and
ahead of everything else that is waiting. Screenshot reads let a waiting download go
first, and list reading (sync, most seeded, older pages, the background loop) stops
until the download is done. So the tracker never gets two requests less than half a
second apart, and only a download's come that close.

**Most seeded** mirrors the tracker's list sorted by seeders (`?sortby=8`), in the
tracker's order. Opening it reads the first 3 pages again (about 150 torrents, 3 seconds
apart) so the order and counts match the site, at most once every 10 minutes; in between
it shows the copy from the last read. Like New, it lists only unmarked torrents, so
marking one takes it off the list.

To go further back, open the **Sync page** (the button beside **Sync now**), pick a date
under **Load older uploads** and press **Start**: bbt reads older list pages one at a time
at the background pace until it has every upload back to that date, and you can close the
page meanwhile. Scrolling to the end of **Everything** also loads one older page per
load. Both share a budget of 120 older pages a day (about 20 days of uploads); a load
that needs more carries on the next day.

The Sync page also shows what the background loop is doing, how many tracker requests
bbt made today, every day bbt has uploads for (coloured by how fresh their counts are),
and the last 50 syncs, list reads and passes. **Pause background** stops all background
work until **Resume**.

## Background refreshing

While the server runs, it keeps counts fresh a list page (50 torrents) at a time, never one torrent at a time:

- every 2 minutes the newest page, and every 10 minutes the one after it, for the **Ratio** list (`BBT_WATCH=off` stops these)
- every 15 minutes, a sync like **Sync now**, so new uploads arrive on their own
- every 4 hours, the 3 pages of **Most seeded**
- older uploads back to a date, when started from the Sync page
- every 4 hours, a pass over the last 14 days back to the oldest unmarked torrent (about 85 pages), spread over about 3 hours
- once a day, a pass over the older days back to the oldest unmarked torrent, spread over about 12 hours

At most 2 requests a minute (`BBT_REFRESH_PER_MIN`, 1 to 5), nothing from 02:00 to 08:00 (`BBT_QUIET_HOURS`), and a pass never reads past the range bbt already has every upload of. A captcha, a login problem, unread mail or any page bbt doesn't recognise stops it until you press **Resume** under the sync button; a network error only waits 5 minutes. `BBT_REFRESH=off` turns it off.

## When something is slow

bbt writes timings to `perf.log` next to the database (`./data/perf.log` with Docker) and
keeps the last 3 days. One line per event, numbers only: no addresses, links or titles.

- `request`: one turn with the tracker. `kind` says what for (`download`, `details`,
  `counts`, `watch`, `sync`, `top`, `older`, `backfill`, `pass`, `pass_old`), `queue_ms`
  how long it waited for the client, `gap_ms` how long for the request gap, `tracker_ms`
  how long the tracker took.
- `download`: a whole download inside bbt, with its three requests and the countdown
  added up; `other_ms` is whatever is left.
- `click`: the same download timed by the browser from the click: `sent_ms` when the
  request left the browser, `first_byte_ms` when the answer started, `saved_ms` when the
  file was saved.
- `image`: a picture that took over 3 seconds; `queued_ms` is how long the browser held
  it back before asking.

http://localhost:24781/api/perf sums the file up: how many of each event, the middle,
95th percentile and worst of each timing, and the latest slow lines as written. For a
download that was slow, compare its `click` line with its `download` line: a late
`sent_ms` is the browser waiting for a free connection, a large `queue_ms` is bbt
waiting for the tracker client, a large `tracker_ms` is the tracker itself.

## Ratio list

**Ratio** holds unmarked uploads from the last 8 hours worth downloading to build your ratio, ranked by the Ratio builder model below, and leaves out any with fewer than one leecher for every two seeders. Leechers per seeder fall from about 4 in an upload's first hours to under 0.5 by 8 hours, so that is the window. The list reloads from bbt every 15 seconds while it's on screen (no tracker request), each row shows leechers/seeders with the change over the last hour, and **Download** saves the .torrent and moves it to Downloaded. `#ratio` opens it directly.

## Ranking models

**Sort › Ranked** orders a list by a model instead of one count; the number column then shows each torrent's place. The models live in `crates/server/src/rank.rs`; a new one is one scoring function plus a line in `MODELS`.

| Model | Score |
|---|---|
| Hot | (seeders + 2 × leechers) / (hours since upload + 2)^1.5 |
| Demand | (snatched + 20) / (days since upload + 2) |
| Trending | new snatches, plus half the new leechers, per hour over the last day; needs two saved readings |
| Best grab | Hot × up to 1.5 when free × a bonus when leechers outnumber seeders, ÷ (1 + GB)^0.3 |
| Ratio builder | leechers per seeder (at most 10) × ln(1 + leechers) × freshness (half at 4 hours, near 0 by 8) × leechers joining over the last hour × up to 1.5 when free × a size factor (best from 2 to 20 GB) |
| Your taste | how keen you were on torrents with the same uploader, category and size band |
| Your taste × Hot | both multiplied |

Each is judged against your marks: Viewed 0, View later 1, Download later 2, Downloaded 3, with torrents marked Viewed more than 20 at a time left out. **Settings › Ranking** (or `cargo run -p bbt-server -- evaluate [--days N]`) shows three comparisons, each with Newest and Most seeders as baselines:

- **Live**: when you mark a torrent, every model's place for it among the last 14 days' unmarked torrents is saved, so nothing is judged with hindsight.
- **Backtest, honest**: each upload day's marked torrents, ranked with the counts bbt had saved before you started on them. bbt saves a torrent's counts whenever they change, so this fills in over the coming weeks.
- **Backtest, hindsight**: the same with today's counts. Available at once, but it flatters models that use counts.

Each shows the share of your marks' weight in the model's top 10% (random is about 10%) and how often a torrent you wanted more was ranked above one you wanted less (random is 0.50). Your taste only ever learns from marks made before the ones it is judged on.

`cargo run -p bbt-server -- sync [--max-pages N]` runs one sync from the terminal.

## Commit hooks

`git config core.hooksPath .githooks` turns on the checks in `.githooks/`: commit
subjects must be `type(scope): message`, and pushes are refused for commits not
authored with the GitHub no-reply address.
