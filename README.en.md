<a id="top"></a>
<div align="center">

[![阅读中文版](https://img.shields.io/badge/阅读-中文-1f6feb?style=for-the-badge)](README.md) [![English](https://img.shields.io/badge/English-6e7681?style=for-the-badge)](README.en.md)

  <img src="assets/icon.png" alt="DBCubby" width="96" />

# DBCubby

**A light, fast database client you can use safely even if databases are new to you**

Connect to your project's database, look at the data, ask questions in plain words and run a health check. Risky changes are backed up first, so mistakes can be undone.

[![Latest release](https://img.shields.io/github/v/release/cj-fan-fan/dbcubby?label=latest)](https://github.com/cj-fan-fan/dbcubby/releases/latest)
[![Platforms](https://img.shields.io/badge/platforms-macOS_12%2B_Apple_silicon_%7C_Windows_10%2F11_64--bit-555555)](#download)
[![Databases](https://img.shields.io/badge/databases-MySQL_%7C_PostgreSQL_%7C_SQLite_%7C_MongoDB_%7C_Redis-336791)](#capabilities)
[![Tauri](https://img.shields.io/badge/Tauri-2-24C8DB?logo=tauri&logoColor=white)](https://github.com/tauri-apps/tauri)
[![Rust](https://img.shields.io/badge/Rust-1.100%2B-000000?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![React](https://img.shields.io/badge/React-18-149ECA?logo=react&logoColor=white)](https://react.dev/)
[![License](https://img.shields.io/badge/license-GPL--3.0-blue)](LICENSE)

[Quick start](#quick-start) · [Features](#capabilities) · [Architecture](#architecture) · [Walkthroughs](#walkthroughs) · [Data and security](#security) · [From source](#from-source) · [FAQ](#faq)

</div>

---

DBCubby is a light, fast database client for MySQL, PostgreSQL, SQLite, MongoDB and Redis, on Mac and Windows. Use simple mode if you are new to databases, or the full interface if you are not. Available in Chinese and English.

Simple mode is for people who build projects with AI but don't know databases well. Open your project folder to connect, ask a question in one sentence, or run a health check with one click. Risky changes are backed up first, so you can restore if something goes wrong. The full interface is a regular database client: query editor, table editing, table design, ER diagrams, import and export, schema and data comparison, users and privileges. Both have exactly the same protections.

AI is optional, and everything else works without it. Ask and the AI query writer use the AI you choose: Claude Code on your computer, the Claude API, or an OpenAI-compatible endpoint such as Ollama. By default only structure and notes are sent, never data. AI tools like Claude Code and Cursor can also read your databases through DBCubby, but only the connections you open to them, one by one. You approve every write, and they never see your passwords.

**Where things stand:** There are downloads for Mac (Apple silicon) and Windows, and from 1.18.0 on the app updates itself. There is no version for Intel Macs. The Windows version has been tried on both Windows 11 and Windows 10. On MariaDB 10.11 to 13.x, AI tools read structure and data; Ask can't take questions there yet and waits for a later version; approved writes work as usual. From 2.0.0 on, the source code is here too, under GPL-3.0; [Running from source](#from-source) says how to build it. See [What's done and what isn't](#status).

<a id="why"></a>
## Why DBCubby

When you build with AI, the AI set up the database and a migration made the tables, but when something breaks, you're the one who has to look. Some common questions:

- **Which database is my project using?** Open the project folder. DBCubby reads the settings of `.env`, Prisma, Drizzle, Supabase, Knex, Django and Rails, lists the databases it finds and sets up the connections in one go. It only reads files and never runs your project's code.
- **What's actually in there?** In simple mode, tables open read-only by default. Next to a foreign key, grey text says what it points to, and status codes, amounts stored in cents and timestamps can be shown in plain words, following your notes.
- **How do I look something up without SQL?** Ask in one sentence in Ask. The AI writes the query, DBCubby runs it read-only, and you get a one-line answer with a table or chart, plus how it understood your question.
- **Is my database safe?** The health check looks, read-only, at who can get in, row-level security (RLS), accounts and backups. Findings are sorted into Danger, Suggestion, OK and Not Checked, and each one can be copied to your AI to fix.
- **What if I change the wrong thing?** Risky changes are backed up first, and while the app is open, new connections get a snapshot every day by default. You see a preview before restoring, and you can undo the restore.
- **Can I trust AI tools near my database?** When Claude Code, Cursor and the like go through DBCubby, you decide how far each connection is open. You approve each write in a popup, and every call is logged.

It's made for two kinds of people: those who build with AI and don't know databases well, who can use simple mode, and those who know databases, who can use the full interface. You can switch at any time.

<a id="capabilities"></a>
## Features

| Feature | What it does | Where to find it |
| --- | --- | --- |
| **Connect Your Project** | Opens a project folder, reads the database settings in it and creates the connections in one go; you can also paste a connection string. Anything uncertain is treated as production | Home: “Open Project Folder…”, “Or paste a connection string”; File › Open Project Folder… |
| **Sample database** | Creates a small shop database in the app's own folder to try things on | Home: “Try a Sample Database” |
| **Viewing and editing data** | In simple mode tables are read-only until you click “Edit”; you see a preview before saving, and the rows are backed up first | Click a table in the sidebar; “Edit” on the table toolbar |
| **Ask** | Ask in one sentence, get a one-line answer and a table or chart; read-only | Home: “Ask a Question”; sidebar right-click “Ask…”; Tools › Ask |
| **AI query writer** | Say what you want and the AI writes the statement; it goes into the editor only when you accept it, and you run it yourself | Query › Ask AI to Write a Query… (⌘I in the editor) |
| **Check SQL** | Without AI, uses the table structure to catch common mistakes: joins that multiply rows, `= NULL`, UPDATE or DELETE with no WHERE, and more | Query › Check SQL |
| **Health check** | Read-only checks of access, RLS, accounts and backups; each finding has “Copy for Your AI” | Home: “Health Check”; sidebar right-click “Health Check…”; Tools › Database Health Check |
| **Backup & Restore** | Backs up before risky changes and takes regular snapshots; preview before restoring, and “Undo Restore” afterwards | Home: “Backup & Restore”; sidebar right-click “Backup & Restore…” |
| **Database Notes** | Notes on tables and columns, what values mean, and terms, for you and for AI; kept on your computer only | Home: “Database Notes”; Tools › Database Notes (⌥⌘I) |
| **Find in Database** | Looks for a value in every table of a database; read-only | Sidebar right-click “Find in Database…”; Tools › Find in Database… |
| **AI agents** | Lets Claude Code, Cursor, Codex and Claude Desktop read your databases through DBCubby; each connection is opened separately, and you approve writes | Settings › AI Agents; calls are listed in Tools › Agent Activity… (⌥⌘K) |
| **Query editor** | SQL and MongoDB queries with completion; dangerous statements and production databases ask first | File › New Query (⌘T) |
| **Table structure** | New tables, table design, ER diagrams | File › New Table… / Design Table / ER Diagram |
| **Import and export** | Export, import data, run SQL files, dump a database, generate test data | File › Export… / Import Data… / Run SQL File… / Dump Database… / Generate Test Data… |
| **Compare and snapshot** | Compare schemas, compare data, save schema snapshots | Tools › Compare Schemas… / Compare Data… / Save Schema Snapshot… |
| **Server and accounts** | Server status, users and privileges, scheduled tasks | Tools › Server Status / Users & Privileges (⌥⌘U) / Scheduled Tasks… (⌥⌘J) |
| **Glossary** | Common database words, explained when you click them | View › Glossary; “Glossary” at the bottom of Home |
| **Simple mode** | Two interfaces, simple and full, with the same protections | View › Simple Mode (⌥⌘0); Settings › General › Interface |

On Windows, all of these menus are in the ☰ menu, ⌘ is Ctrl and ⌥⌘ is Alt. In simple mode, anything not listed in the Tools menu is under “More”.

![Health check: a suggestion on the sample database, opened to show what can happen, how to fix it and why](assets/health-en.png)

<a id="quick-start"></a>
## Quick start

<a id="download"></a>
### Download

Get the latest version from [Releases](https://github.com/cj-fan-fan/dbcubby/releases/latest):

| System | File |
| --- | --- |
| Mac (Apple silicon, macOS 12 or later) | `DBCubby_<version>_aarch64.dmg` |
| Windows 11 or Windows 10 (64-bit) | `DBCubby_<version>_x64-setup.exe` |

There is no version for Intel Macs. The Windows version has been tried on both Windows 11 and Windows 10.

The other files there (`.app.tar.gz`, `.minisig`, `latest.json`) are what the app updates itself from. You don't need them.

### Security prompts the first time you open it

DBCubby isn't signed with a paid Apple or Windows certificate, so your system will say it can't verify the app. Download it only from Releases on this page. Each version comes with its SHA-256 so you can check the file.

**Mac**

1. Open the dmg, drag DBCubby to Applications, then open it from Applications.
2. If you see “Apple could not verify…”, click Done. Don't click Move to Trash. (macOS 12–14 says the developer cannot be verified; click OK.)
3. Open System Settings › Privacy & Security, scroll down to Security (on macOS 12: System Preferences › Security & Privacy › General), click Open Anyway, enter your login password, then click Open Anyway again. It won't ask after that.
4. Once you have saved a password, macOS asks whether DBCubby may read the Keychain the first time it's needed: enter your Mac login password and click Always Allow. It asks once more after each update.

Or run this in Terminal instead of steps 2 and 3:

```sh
xattr -dr com.apple.quarantine "/Applications/DBCubby.app"
```

**Windows**

1. If Edge says the file “isn't commonly downloaded”, move the pointer over the download, click …, choose Keep, then click the arrow next to Delete and choose Keep anyway.
2. Run the installer. If you see “Windows protected your PC”, click More info, then Run anyway.
3. If Smart App Control is on in Windows 11, it may block the installer with no Run anyway button. DBCubby can't be installed then.

### Connecting your first database

1. The first time, DBCubby asks “Are you familiar with databases?”. Choose “Not really” for simple mode or “Yes” for the full interface. You can switch later in **Settings › General › Interface** or with **View › Simple Mode**.
2. In simple mode, Home offers three ways in:
   - **Open Project Folder…**: pick your project. DBCubby lists the databases it found; click **Create N Connections**.
   - **Or paste a connection string**: paste something like `postgres://…` or `mysql://…` and click **Connect**.
   - **Try a Sample Database**: creates a small shop database, nothing to fill in.
3. In the full interface, use **File › New Connection…** (⌘N): enter the host, port, user name and password, and set up SSH or TLS if you need it.

Once you're connected, Home asks “What would you like to do?”: Ask a Question, Health Check, Backup & Restore or Database Notes.

![Simple mode's Home: open a project folder, paste a connection string, or try the sample database](assets/home-en.png)

### Updating

**From 1.18.0 on, update inside the app.**

- DBCubby looks for a new version after it opens, then at most once a day. When there is one, a line appears under the tabs.
- To look right away: **DBCubby › Check for Updates…** on a Mac, **☰ › Check for Updates…** on Windows.
- Read what's new, click **Download**, and when that's done click **Install and Reopen**. If there are unsaved changes, open transactions or running tasks, you're asked first.
- You can also choose Not This Time or Skip This Version. To stop it looking by itself, turn that off in **Settings › General › Updates**.
- The downloaded file carries the author's signature, and DBCubby only installs it after checking that.
- On a Mac, DBCubby has to be in the Applications folder first. It can't be updated inside the dmg.
- A copy you build yourself from the source doesn't check for updates, and About says “Self-built”; see [Running from source](#from-source).

**1.17.0 and earlier don't have this, so install the new version by hand once.** Quit DBCubby (on Windows: exit it), then download the new version:

- Mac: open the dmg, drag DBCubby to Applications and choose Replace.
- Windows: run the new installer. You don't have to uninstall the old version first.
- AI tools (Claude Code, Cursor and others) can stay open, but open them again once afterwards. Later updates don't need that.

Your connections, passwords, settings and backups stay.

### Check your download

Compare the result with `SHA256SUMS.txt` in Releases:

```sh
# Mac
shasum -a 256 ~/Downloads/DBCubby_<version>_aarch64.dmg
# Windows (PowerShell)
Get-FileHash "$HOME\Downloads\DBCubby_<version>_x64-setup.exe"
```

<a id="architecture"></a>
## Architecture

```mermaid
flowchart LR
    App["DBCubby app<br/>Tauri 2 · Rust · React"]
    DB[("Your databases<br/>MySQL · PostgreSQL · SQLite<br/>MongoDB · Redis")]
    Secrets[("Passwords<br/>Mac: Keychain<br/>Windows: encrypted file + Credential Manager")]
    Local[("Local data folder<br/>connections · history · notes · encrypted backups")]
    Tools["AI tools<br/>Claude Code · Cursor · Codex · Claude Desktop"]
    AI["The AI service you set up<br/>local Claude Code · Claude API · OpenAI-compatible endpoint"]
    GH["GitHub Releases<br/>installers and update files"]

    App -->|"direct · SSH tunnel · TLS"| DB
    App --- Secrets
    App --- Local
    Tools -->|"MCP: db-client --mcp<br/>this computer only · only connections you open"| App
    App -->|"Ask · AI query writer<br/>structure and notes by default"| AI
    App -->|"reads latest.json · checks the signature"| GH
```

### What each part does

| Part | What it does |
| --- | --- |
| **DBCubby app** | The interface, database connections, running queries, backup and restore. Database connections are only ever made inside the app |
| **Your databases** | Connected directly, or through an SSH tunnel or TLS. DBCubby keeps its own notes, backups and history on your computer, not in your database |
| **Passwords** | On a Mac, in the Keychain, all in one item; on Windows, encrypted with AES-256-GCM in `secrets.dbcs`, with the master key in Windows Credential Manager |
| **Local data folder** | Connection settings (without passwords), query history, favorites, notes, health check results and backups; backups are encrypted with AES-256-GCM |
| **AI tools** | Connect to DBCubby through `db-client --mcp` (a Unix socket on a Mac, a named pipe on Windows), only for the current user on this computer. They never get passwords and only see the connections you open |
| **AI service** | Contacted only when you use Ask, the AI query writer and similar features; what is sent is set per connection |
| **GitHub Releases** | Holds the installers and update files. Checking for updates only reads one public `latest.json`, and the author's signature is checked before installing |

<a id="walkthroughs"></a>
## Three walkthroughs

### A. Connect your project

1. On simple mode's Home, click “Open Project Folder…” and pick the project's folder.
2. DBCubby only reads settings files (`.env`, the settings of Prisma, Drizzle, Supabase, Knex, Django and Rails, and SQLite files) and lists the databases it finds. Lines in `.env` that aren't about the database are dropped as soon as they're read and never stored.
3. Check whether each database is production. Anything uncertain is already marked production, with the reason; you can change it.
4. Click “Create N Connections”. Passwords go straight into the Keychain (an encrypted file on Windows) and never show in the interface.
5. When you open the project again and an address or password has changed, DBCubby asks before updating anything. It never changes them quietly.

Turso / libSQL, Firebase, Cloudflare D1 and SQL Server aren't supported yet; CockroachDB connects as PostgreSQL.

### B. Ask a question in one sentence

1. Pick a connection, then click “Ask a Question” on Home, or right-click the connection in the sidebar and choose “Ask…”.
2. Type a question, such as “How much did each product category sell in 2023?”.
3. The AI writes a query and DBCubby runs it read-only. The numbers in the answer are filled in by the app from the results, not written by the AI.
4. Look at “Here’s how I understood it” and fix anything that's off, then ask again. “How it was looked up” shows the query; you can copy it or open it in a query tab.
5. To keep going, click “Follow Up”; for a new topic, click “New Question”.

By default only structure and notes are sent, so the AI never sees the results. To let it, first turn that on for the connection, then click “Let AI Read the Result”; on production databases results are never sent. Questions that would change data are never run, and on production databases you click “Run” even for reads.

![Ask: a one-line answer, the result table and “Here’s how I understood it”](assets/ask-en.png)

### C. Automatic backup before changing data

1. Click “Edit” on the table toolbar, change a few values and click “Save”.
2. The confirmation has one more line: “Backs up the rows of … it changes first”. The change only runs after the backup is written and read back; if the backup fails, nothing runs unless you choose “Run Without Backup”.
3. Changed the wrong thing? Right-click the connection in the sidebar, choose “Backup & Restore…”, find the backup from before the change, look at the preview, then restore.
4. Before restoring, DBCubby backs up how things are now; afterwards you can click “Undo Restore”.
5. While the app is open, new connections get a snapshot every day by default, and the last 7 are kept.

![Viewing data in simple mode: read-only by default, foreign keys show what they point to, statuses in plain words](assets/table-en.png)

<a id="security"></a>
## Data and security

### Where your data is

Connections, passwords, query history and backups stay on your computer. When you use an AI feature, its content goes to the AI service you set up. Checking for updates only reads one public file from GitHub, and the request says nothing about you or this computer; as with any web page, GitHub can see your IP address.

| What | Mac | Windows |
| --- | --- | --- |
| Connection settings (without passwords), history, favorites, notes, settings, backups | `~/Library/Application Support/dev.dbclient.desktop/` | `%LOCALAPPDATA%\dev.dbclient.desktop\` |
| Passwords | The `dev.dbclient.desktop` item in the Keychain | The encrypted `secrets.dbcs` in the folder above, with the master key in Credential Manager |
| The app itself | `/Applications/DBCubby.app` | `%LOCALAPPDATA%\DBCubby\` |

### What goes to the AI

- Each connection has three levels: “Nothing”, “Structure and notes only” (the default) and “Sample data allowed”. Production connections go no further than “Structure and notes only”.
- Host, port, user name, password and connection string are never sent.
- “Preview What’s Sent” shows everything that will go out this time.
- A connection can be set to “Local or LAN models only”.

### AI tools (MCP)

- Off by default. Nothing listens until you turn on “Allow AI agent access” in **Settings › AI Agents**.
- Every connection starts at “Off”. You can choose “Schema Only”, “Read-only Queries” or “Read and Write”; production connections go no further than “Read-only Queries”.
- You approve each write in a popup. No answer within 2 minutes counts as a refusal.
- Every call is listed in Agent Activity, and the status bar has “Pause All Agent Access”.
- AI tools can't read account password hashes, the SQL text other sessions are running, or the PostgreSQL settings that may hold passwords, and they don't read MongoDB's own admin, local and config databases.
- Before the approval window opens, a change is only tried out when it can be taken back (a MariaDB sequence can't, so it isn't tried), so after you deny it nothing in the database has changed. Of Redis module commands, only those DBCubby knows to be read-only run without your approval.
- For production databases, open only “Read-only Queries”, and use “Create Read-only Account…” to give AI tools an account of their own that can only read.

### Read-only features and backups

- Ask, the health check and Find in Database only read. That is enforced by the database itself (read-only transactions, files opened read-only), not just by checking the statement.
- Values the health check samples are judged in memory only; they are never shown, saved or sent.
- Backups stay on your computer, encrypted with AES-256-GCM. They use at most 2 GB by default; change that in **Settings › Backups**.
- This can only spot and undo changes afterwards. It can't stop AI or scripts that go around DBCubby and change the database directly.

<a id="status"></a>
## What's done and what isn't

### Done

| Area | Status |
| --- | --- |
| Databases | MySQL, PostgreSQL, SQLite, MongoDB, Redis; MariaDB connects too |
| Connecting | Direct, SSH tunnel, TLS; transaction-mode poolers such as PgBouncer |
| Systems | Mac (Apple silicon, macOS 12 or later), Windows 11 and Windows 10 (64-bit) |
| Interface | Simple mode and the full interface; Chinese and English |
| AI | Ask, the AI query writer, explaining a statement, why a query is slow, fixing an error, drafting notes; AI tools read through MCP (MariaDB 10.11 to 13.x too, from 2.0.0 on) and you approve writes |
| Safety net | Backup before changes, regular snapshots, restore after a preview, undo a restore, spotting changes made elsewhere |
| Updates | From 1.18.0 on, in the app, installed only after the signature is checked |
| Source code | Public from 2.0.0 on, under GPL-3.0. A copy you build yourself doesn't check for updates, and About says “Self-built” |
| Open-source components | The licenses of DBCubby and of every third-party component can be read in the app: on the Mac under Help › Open-Source Components, on Windows under Open-Source Components in About |

### Not done

| Area | Status |
| --- | --- |
| Intel Macs | No version for them |
| Ask on MariaDB | Can't take questions yet; that waits for a later version. AI tools read structure and data on MariaDB 10.11 to 13.x; please upgrade older servers first, and major versions from 14 on haven't been tried yet, so they wait for a DBCubby update |
| Ask and the AI query writer on Redis | Not supported yet |
| Servers that only look like MySQL, such as TiDB and PlanetScale | You can connect and run queries as usual; AI tools and Ask don't read their structure or data |
| Turso / libSQL, Firebase, Cloudflare D1, SQL Server | Not supported yet; CockroachDB connects as PostgreSQL |
| Point-in-time recovery, cloud backups, restoring into a different kind of database | Not planned |
| Stopping changes that go around DBCubby | Not possible; they can only be spotted afterwards and undone from a backup |
| Code signing certificates | Not bought, so the first launch shows security prompts |

<a id="from-source"></a>
## Running from source

These steps were checked on an Apple silicon Mac. For building on Windows, see [docs/windows.md](docs/windows.md).

### 1. Prerequisites

| What | Version | What it's for |
| --- | --- | --- |
| macOS | 12 or later, Apple silicon | Building, running and packaging the Mac app |
| Xcode Command Line Tools | Installed; the full Xcode isn't needed | Compiling Rust and the system parts |
| Node.js / npm | Node.js 22 (22.12 or later), 24 or 26 | The front end, the Tauri CLI, front-end tests |
| Rust | stable, 1.100 or later | The back end |
| Git | Any recent version | Getting the source; the build reads the last commit's hash and date for the About box |
| Docker | Optional | Only for the database integration tests |

Install Node.js from [nodejs.org](https://nodejs.org/) and Rust as described on [rustup.rs](https://rustup.rs/). Then check:

```sh
xcode-select -p     # prints a path if the Xcode Command Line Tools are installed
node --version      # v22.12 or a later v22, or v24 or v26
rustc --version     # 1.100 or later
```

If your Rust is older than 1.100, run `rustup update stable` first.

### 2. Get the source and install dependencies

```sh
git clone https://github.com/cj-fan-fan/dbcubby.git
cd dbcubby
npm ci
```

The Tauri CLI is an npm dev dependency, so `npm ci` installs it; no `cargo install` needed. Rust dependencies are downloaded on the first build.

### 3. Run the development build

```sh
npm run tauri dev
```

- This starts the front-end dev server (`http://localhost:1420`), then builds and opens the app. The first Rust build takes a few minutes.
- The development build keeps its data in `~/Library/Application Support/dev.dbclient.desktop.dev/`. Passwords go in a `passwords.json` there that only you can read, not in the Keychain.
- The connection list, `connections.json`, is the same file the installed DBCubby uses, in `~/Library/Application Support/dev.dbclient.desktop/`. To keep the two fully apart, set the environment variable `DBCLIENT_DEV_DATA_ROOT` to an empty folder before starting; the development build then keeps the connection list and its data under it.
- To have data to look at right away, click “Try a Sample Database” on simple mode's Home, or use **File › New Connection…**, choose SQLite and open `examples/sample.sqlite`.
- In the development build, “Add to Claude Code…” is greyed out, so the program path inside `target/debug` never ends up in your Claude Code settings.

### 4. Package

```sh
APPLE_SIGNING_IDENTITY=- npm run tauri build
```

- This makes `src-tauri/target/release/bundle/macos/DBCubby.app`, signed ad hoc.
- Without `APPLE_SIGNING_IDENTITY=-`, the script looks in your Keychain for the first “Apple Development” certificate and signs with it, and the name on that certificate ends up in the package.
- The package also keeps folder paths of the computer it was built on (`/Users/<account>/…`, in the source locations its error messages carry). That’s fine for your own use; know it before you give the package to someone else.
- Your own build has the same identifier as the official one (`dev.dbclient.desktop`), so it shares the data folder and the Keychain item. After each new build, macOS asks again the first time it reads the Keychain.
- Your own build says “Self-built” in About. It doesn’t check for updates, and an official update never replaces it. For a new version, pull the new code and build again, or download the official build from [Releases](https://github.com/cj-fan-fan/dbcubby/releases). If you change a data format, use another identifier (or set `DBCLIENT_DEV_DATA_ROOT` while developing) so the official build never meets files it can’t read.
- How the release dmg and update packages are made and signed: [docs/release-steps.md](docs/release-steps.md).

<a id="development"></a>
## Development and checks

### Before you commit

```sh
npm run build       # TypeScript type check + front-end build
npm test            # front-end unit tests (vitest)
cd src-tauri
cargo test          # Rust unit tests, plus end-to-end tests on examples/sample.sqlite
cargo clippy --all-targets -- -D warnings
```

- These four need no database of your own: without the environment variables below, the PostgreSQL, MySQL, MongoDB and Redis parts are skipped and only SQLite's run.
- One more test, `keychain_roundtrip`, doesn't run by default because it reads and writes the login Keychain (service `dev.dbclient.desktop.test`; it removes its own item). You only need it after changing the Keychain code.

### Database integration tests (optional)

Each kind of database is tested only when its environment variable is set. The tests create tables, databases or keys with a fixed prefix (such as `n114_…`) and remove them afterwards. Use a database set aside for testing, never one with real data.

| What | Environment variable | Test database (service in `docker-compose.yml`) |
| --- | --- | --- |
| PostgreSQL | `TEST_PG_URL` | `postgres` |
| MySQL | `TEST_MYSQL_URL`; the triggers and table-lock tests also need `TEST_MYSQL_ROOT_URL` | `mysql` |
| MongoDB | `TEST_MONGO_URL` | `mongodb` |
| Redis | `TEST_REDIS_URL`; cluster `TEST_REDIS_CLUSTER`, sentinel `TEST_REDIS_SENTINEL`, ACL file `TEST_REDIS_ACLFILE_URL` | `redis`, `redis-cluster`, `redis-sentinel`, `redis-aclfile` |
| Transaction-mode pooler | `TEST_PGBOUNCER_URL` | `pgbouncer` |
| PostgreSQL set up like Supabase | `TEST_SUPA_PG_URL` | `supabase-pg` |
| SSH tunnels and TLS | `TEST_SSH`, `TEST_SSH_JUMP`, `TEST_TLS`, `TEST_SECRETS_DIR` | The separate `docker-compose.ssh-tls.yml`; make the certificates and keys with `scripts/gen-test-secrets.sh` |
| Other versions and servers: MariaDB, MySQL 5.7 / 8.0 / 9.x, MongoDB 4.4 / 7, Redis with modules and so on | `TEST_MARIADB_URL`, `TEST_MYSQL57_URL` and more; every variable is in [“只有 Docker 时怎么跑” in docs/development.md](docs/development.md#只有-docker-时怎么跑) (in Chinese) | Containers you start yourself with `docker run`; that section has examples |

List every service in the two compose files:

```sh
docker compose -f docker-compose.yml -f docker-compose.ssh-tls.yml config --services
```

What address and privileges each variable needs, which ones can stay unset, and which test files it turns on, is in [docs/development.md](docs/development.md) (in Chinese) and at the top of `docker-compose.yml`.

<a id="layout"></a>
## Repository layout

```text
dbcubby/
├── src/                     # front end: React + TypeScript
│   ├── App.tsx              # entry point of the interface
│   ├── components/          # the interface of each feature: grid, editor, Ask, health check, backups, settings…
│   ├── lib/                 # calls into the back end, and rules with no interface (Check SQL, display rules…)
│   ├── stores/              # interface state (Zustand)
│   └── i18n/                # Chinese, English, and the Windows wording
├── src-tauri/               # back end: Rust + Tauri 2
│   ├── src/lib.rs           # app entry point: state, menus, commands
│   ├── src/drivers/         # connections and queries for the five databases
│   ├── src/agent/           # the AI tool (MCP) channel, permissions and approvals
│   ├── src/backup/          # backup before changes, snapshots and restore
│   ├── src/qa/ health/ find/ notes/   # Ask, health check, Find in Database, Database Notes
│   ├── src/platform/        # code that depends on the system (Mac, Windows)
│   ├── src/update/          # in-app updates
│   ├── tests/               # integration tests; fixtures/ has sample projects for them
│   └── tauri.conf.json      # name, version, identifier and packaging settings
├── docs/                    # design, install, release and feature notes
├── examples/                # the sample database sample.sqlite and setup scripts for each database
├── docker/                  # test database settings, used with docker-compose*.yml
├── scripts/                 # packaging, release, compatibility and update-test scripts
├── tools/update-signer/     # the small tool that signs updates at release time
└── assets/                  # front page images and icon sources
```

`node_modules/`, `dist/` and `src-tauri/target/` are made when you install and build, and aren't committed.

<a id="documentation"></a>
## Documentation

The detailed docs are in Chinese; issues and pull requests in English are welcome.

| Topic | Document |
| --- | --- |
| Installing, updating, where data is, removing everything | [docs/install.md](docs/install.md) |
| How far each database and feature goes | [docs/features.md](docs/features.md) |
| AI tools: connecting, the security model and its known limits; Database Notes; the AI query writer | [docs/agent.md](docs/agent.md) |
| Startup, memory and size | [docs/performance.md](docs/performance.md) |
| Architecture and folders | [docs/architecture.md](docs/architecture.md) |
| The Windows version | [docs/windows.md](docs/windows.md) |
| Simple mode | [docs/novice.md](docs/novice.md) |
| Ask | [docs/qa.md](docs/qa.md) |
| Health check | [docs/health.md](docs/health.md) |
| Backup & Restore | [docs/backup.md](docs/backup.md) |
| Find in Database | [docs/find.md](docs/find.md) |
| Connect Your Project: which files are read, rules for each hosting provider | [docs/providers.md](docs/providers.md) |
| Interface wording, Chinese and English | [docs/i18n-glossary.md](docs/i18n-glossary.md) |
| All the tests, test databases, packaging and signing | [docs/development.md](docs/development.md) |
| Contributing (in English and Chinese) | [CONTRIBUTING.md](CONTRIBUTING.md) |
| Reporting a security problem (in English and Chinese) | [SECURITY.md](SECURITY.md) |
| Making a release | [docs/release-steps.md](docs/release-steps.md) |
| What changed in each version | [docs/CHANGELOG.md](docs/CHANGELOG.md) |

<a id="contributing"></a>
## Contributing

- Before changing something, read [docs/architecture.md](docs/architecture.md) and the document for that feature.
- Every sentence in the interface is written in both Chinese and English: `src/i18n/zh` and `src/i18n/en` for the front end, `src-tauri/src/i18n/msg/` for the back end. Text that mentions Mac things such as Finder or the Keychain also needs its Windows wording in `src/i18n/win/`; if it's missing, `npm test` and `cargo test` fail. For wording, see [docs/i18n-glossary.md](docs/i18n-glossary.md).
- Code that depends on the system goes in `src-tauri/src/platform/`; everything else calls it instead of checking the system itself.
- Run the four commands under “Before you commit” first.
- Examples and tests use made-up data only: no real connections, passwords or keys.
- Questions and suggestions go to [Issues](https://github.com/cj-fan-fan/dbcubby/issues). Issues are public, so don't post passwords, connection addresses or real data.

<a id="license"></a>
## License

DBCubby's source code is licensed under [GPL-3.0](LICENSE) (version 3 only). Two more files:

- [TRADEMARKS.md](TRADEMARKS.md): the name "DBCubby" and the bear logo, as trademarks, aren't licensed with it (the GPL's section 7(e)). If you give a modified version to others, please give it another name and icon. The license of the code itself isn't affected.
- [LICENSE-WEBVIEW2.md](LICENSE-WEBVIEW2.md): an additional permission under the GPL's section 7, so the program may be passed on together with Microsoft's WebView2Loader, which the Windows installer carries and which Microsoft provides only in compiled form.

<a id="faq"></a>
## FAQ

<details>
<summary><strong>After every update, my Mac asks again about the Keychain</strong></summary>

That's expected. DBCubby has no paid signing certificate, so to macOS every new version is a different program. All passwords are in one Keychain item, so each version asks only once: enter your Mac login password and click Always Allow.

</details>

<details>
<summary><strong>Can I use it without setting up AI?</strong></summary>

Yes. Viewing data, queries, the health check, Backup & Restore, Database Notes and Check SQL don't need AI. For Ask and the AI query writer, first pick a source in **Settings › AI**: Local Claude Code, the Claude API or an OpenAI-compatible endpoint.

</details>

<details>
<summary><strong>Can I use a model on my own computer?</strong></summary>

Yes. In **Settings › AI**, choose “OpenAI-compatible endpoint” and enter the address of a service such as Ollama or LM Studio (`http://localhost:11434/v1` by default) and the model name. A connection can also be set to “Local or LAN models only”.

</details>

<details>
<summary><strong>How do I let Claude Code or Cursor read my database through DBCubby?</strong></summary>

Put DBCubby in the Applications folder first, then open it. In **Settings › AI Agents**, turn on “Allow AI agent access”, choose a level for each connection you want to use, then click “Add to Claude Code…”. For Cursor, Codex and Claude Desktop, the settings page has a snippet you can copy.

</details>

<details>
<summary><strong>Does simple mode have fewer protections?</strong></summary>

No. Confirmations for dangerous statements and production databases, backup before changes, the read-only rules and the limits on AI tools are exactly the same in both. Simple mode only shows fewer entry points and uses plainer words.

</details>

<details>
<summary><strong>Could I change a production database by accident?</strong></summary>

On connections marked production, changing data asks for one more confirmation, sometimes with the database name typed in. AI tools can at most read there, Ask never sends results to the AI, and you click “Run” even for reads.

</details>

<details>
<summary><strong>I used to have DB Client</strong></summary>

DB Client was renamed DBCubby in 1.15.1, and your data stays the same. Quit the old app, install the new one, then in **Settings › AI Agents** update any AI tools still registered with the old path. Delete the old app yourself.

</details>

<a id="report"></a>
## Reporting a problem

In the app, open Report a Problem… (in the Help menu on a Mac, in the ☰ menu on Windows) to make a diagnostic file, read it, then attach it to an [issue](https://github.com/cj-fan-fan/dbcubby/issues). Issues are public, so don't post passwords, connection addresses or real data.

### Open-source projects

Thanks to [Tauri](https://github.com/tauri-apps/tauri), [React](https://github.com/facebook/react), [CodeMirror](https://github.com/codemirror/dev), [Glide Data Grid](https://github.com/glideapps/glide-data-grid), [Radix UI](https://github.com/radix-ui/primitives), [Tailwind CSS](https://github.com/tailwindlabs/tailwindcss), [Zustand](https://github.com/pmndrs/zustand), [Lucide](https://github.com/lucide-icons/lucide), [Tokio](https://github.com/tokio-rs/tokio), [rusqlite](https://github.com/rusqlite/rusqlite), [rust-postgres](https://github.com/sfackler/rust-postgres), [mysql_async](https://github.com/blackbeam/mysql_async), [MongoDB Rust Driver](https://github.com/mongodb/mongo-rust-driver), [redis-rs](https://github.com/redis-rs/redis-rs), [russh](https://github.com/Eugeny/russh), [rustls](https://github.com/rustls/rustls), the [MCP Rust SDK](https://github.com/modelcontextprotocol/rust-sdk) and many others. Dependency versions are as in `package-lock.json` and `src-tauri/Cargo.lock`. Third-party components are under their own licenses, whose texts are in [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt), also attached to every release. The app shows them too: on the Mac under Help › Open-Source Components, on Windows under Open-Source Components in About.

[Back to top](#top)
