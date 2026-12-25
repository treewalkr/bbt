use anyhow::{Context, Result, bail};
use bbt_server::api::{self, AppState};
use bbt_server::config::{self, Config};
use bbt_server::store::Store;
use bbt_server::sync::{HARD_MAX_PAGES, Outcome};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

const USAGE: &str = "usage:\n  bbt-server sync [--max-pages N]   (N is 1 to 12, default 12)\n  bbt-server serve [--port N] [--host IP]\n  bbt-server evaluate [--days N]   (compare ranking models against your marks)\n  bbt-server scan [--dry-run] [--server URL] [--client-dir DIR]\n  bbt-server agent [--server URL] [--client-dir DIR]\n  bbt-server agent --install [--server URL] [--client-dir DIR] [--data DIR]\n  bbt-server agent --uninstall [--data DIR]\n    default port 24781; default host is loopback only (127.0.0.1 and ::1).\n    --host 0.0.0.0 listens on every address: only inside a container.\n    scan reads Transmission's records and the disks on this machine and tells bbt\n    (default http://localhost:24781) where each torrent is. --dry-run only prints.\n    agent scans, then stays: when you choose \"Use my copy\" for a download, it puts the\n    file you already have in place for Transmission, without a second copy on disk.\n    It also moves torrents to another drive, and frees the room of files held twice, when\n    you ask for that on the Disks page.\n    agent --install lets bbt's pages start the agent with a button, on a Mac. It starts\n    nothing itself. --data names the folder bbt's database is in; --uninstall takes it back.";

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("sync") => sync_cmd(&args[1..]).await,
        Some("serve") => serve_cmd(&args[1..]).await,
        Some("evaluate") => evaluate_cmd(&args[1..]),
        Some("scan") => scan_cmd(&args[1..]).await,
        Some("agent") => agent_cmd(&args[1..]).await,
        _ => bail!(USAGE),
    }
}

/// Print how each ranking model does against your marks. Reads the database only, so
/// no tracker settings are needed.
fn evaluate_cmd(args: &[String]) -> Result<()> {
    let days = match args {
        [] => None,
        [flag, n] if flag == "--days" => Some(n.parse::<i64>().context(USAGE)?.max(1)),
        _ => bail!(USAGE),
    };
    let db = std::env::var("BBT_DB").unwrap_or_else(|_| "bbt.db".into());
    let store = Store::open(&db).with_context(|| format!("opening {db}"))?;
    let report = bbt_server::evaluate::report(&store, chrono::Utc::now().timestamp(), days)?;
    print!("{}", bbt_server::evaluate::render(&report));
    Ok(())
}

/// Tell bbt where the torrent client's torrents are. Reads the client's records and
/// the disks; needs no tracker settings and never opens the database.
async fn scan_cmd(args: &[String]) -> Result<()> {
    let mut opts = bbt_server::scan::Options {
        server: bbt_server::scan::DEFAULT_SERVER.into(),
        client_dir: Default::default(),
        dry_run: false,
    };
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        match flag.as_str() {
            "--dry-run" => opts.dry_run = true,
            "--server" => opts.server = rest.next().context(USAGE)?.clone(),
            "--client-dir" => opts.client_dir = rest.next().context(USAGE)?.into(),
            _ => bail!(USAGE),
        }
    }
    if opts.client_dir.as_os_str().is_empty() {
        opts.client_dir = bbt_server::scan::default_client_dir()
            .context("can't find Transmission's folder: name it with --client-dir")?;
    }
    bbt_server::scan::run(&opts).await
}

/// Stay beside the torrent client and do the disk work bbt asks for (see `agent`).
/// Like `scan`, it needs no tracker settings and never opens the database.
async fn agent_cmd(args: &[String]) -> Result<()> {
    let mut opts = bbt_server::agent::Options {
        server: bbt_server::scan::DEFAULT_SERVER.into(),
        client_dir: Default::default(),
    };
    let (mut install, mut uninstall, mut data) = (false, false, None);
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        match flag.as_str() {
            "--install" => install = true,
            "--uninstall" => uninstall = true,
            "--data" => data = Some(std::path::PathBuf::from(rest.next().context(USAGE)?)),
            "--server" => opts.server = rest.next().context(USAGE)?.clone(),
            "--client-dir" => opts.client_dir = rest.next().context(USAGE)?.into(),
            _ => bail!(USAGE),
        }
    }
    match (install, uninstall, &data) {
        (true, false, _) => {
            let named = !opts.client_dir.as_os_str().is_empty();
            let setup = bbt_server::starter::Setup {
                server: opts.server,
                client_dir: named.then_some(opts.client_dir),
                data,
            };
            return bbt_server::starter::install(&setup).await;
        }
        (false, true, _) => return bbt_server::starter::uninstall(data.as_deref()),
        (false, false, None) => {}
        _ => bail!(USAGE),
    }
    if opts.client_dir.as_os_str().is_empty() {
        opts.client_dir = bbt_server::scan::default_client_dir()
            .context("can't find Transmission's folder: name it with --client-dir")?;
    }
    bbt_server::agent::run(&opts).await
}

async fn sync_cmd(args: &[String]) -> Result<()> {
    let max_pages = match args {
        [] => HARD_MAX_PAGES,
        [flag, n] if flag == "--max-pages" => n.parse().context(USAGE)?,
        _ => bail!(USAGE),
    };
    if !(1..=HARD_MAX_PAGES).contains(&max_pages) {
        bail!(USAGE);
    }
    let cfg = Config::from_env()?;
    let mut store =
        Store::open(&cfg.db_path).with_context(|| format!("opening {}", cfg.db_path))?;
    let mut client = config::client(&store, &cfg)?;
    let live = config::sync_now(&mut store, &cfg, &mut client, max_pages).await?;
    match live.outcome {
        Outcome::CoolingDown { seconds_left } => {
            println!(
                "Synced recently. Next sync allowed in {} min.",
                (seconds_left + 59) / 60
            );
        }
        Outcome::Done(r) => {
            println!(
                "Read {} page(s), {} requests: {} torrents, {} new. Stopped: {}.",
                r.pages,
                live.requests,
                r.seen,
                r.new_count,
                r.stop.describe()
            );
            println!("Database now holds {} torrents.", store.torrent_count()?);
        }
    }
    Ok(())
}

async fn serve_cmd(args: &[String]) -> Result<()> {
    let (mut port, mut host): (u16, Option<IpAddr>) = (24781, None);
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        let value = rest.next().context(USAGE)?;
        match flag.as_str() {
            "--port" => port = value.parse().context(USAGE)?,
            // An IP address, never a name, so it binds exactly what was asked.
            "--host" => host = Some(value.parse().context(USAGE)?),
            _ => bail!(USAGE),
        }
    }
    let cfg = Config::from_env()?;
    let transmission = bbt_server::transmission::Transmission::from_env();
    if transmission.is_none() {
        println!("TRANSMISSION_RPC_URL is not set: downloads are saved as .torrent files");
    }
    let state = AppState::with_client(&cfg.db_path.clone(), Some(cfg), transmission)?;
    tokio::spawn(bbt_server::refresh::run(state.clone()));
    tokio::spawn(bbt_server::dedup::watch(state.clone()));
    let app = api::router(state);
    if let Some(ip) = host {
        let addr = SocketAddr::from((ip, port));
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("binding {addr}"))?;
        println!("bbt listening on {addr}");
        axum::serve(listener, app).await?;
        return Ok(());
    }
    // Loopback addresses only, never a name: `localhost` resolves to both of these.
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
    let listener = tokio::net::TcpListener::bind(v4)
        .await
        .with_context(|| format!("binding {v4}"))?;
    println!("bbt running at http://localhost:{port}");
    match tokio::net::TcpListener::bind(v6).await {
        Ok(listener6) => {
            tokio::try_join!(
                axum::serve(listener, app.clone()).into_future(),
                axum::serve(listener6, app).into_future(),
            )?;
        }
        // IPv6 loopback can be missing; IPv4 alone still serves localhost.
        Err(_) => axum::serve(listener, app).await?,
    }
    Ok(())
}
