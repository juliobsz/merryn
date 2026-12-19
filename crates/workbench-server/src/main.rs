mod api;
mod mcp;

use std::{
    env, fs,
    io::{self, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
};

use workbench_core::{
    CaptureConfig, EngineHandle, WorkbenchCore,
    assistant::{Policy, Tools, create_token_file},
    engine::ListenerSpec,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const MAX_REQUEST: usize = 1024 * 1024;
const USAGE: &str = "workbench-server [mcp] --project PATH [--create] [--policy PATH]
                 [--listen IP:PORT]... [--api IP:PORT] [--token-file PATH] [--allow-remote]";

struct Args {
    project: PathBuf,
    create: bool,
    stdio: bool,
    api: SocketAddr,
    listen: Vec<SocketAddr>,
    remote: bool,
    token: Option<PathBuf>,
    policy: Policy,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut args = env::args_os().skip(1).peekable();
        let stdio = args.next_if(|a| a == "mcp").is_some();
        let mut project = None;
        let mut create = false;
        let mut remote = false;
        let mut api = "127.0.0.1:8090".parse()?;
        let mut listen = Vec::new();
        let mut token = None;
        let mut policy = Policy::default();
        while let Some(arg) = args.next() {
            let mut next = || args.next().ok_or("missing option value");
            match arg.to_str() {
                Some("--project") => project = Some(PathBuf::from(next()?)),
                Some("--create") => create = true,
                Some("--policy") => policy = serde_json::from_slice(&fs::read(next()?)?)?,
                Some("--listen") if !stdio => listen.push(next()?.to_string_lossy().parse()?),
                Some("--api") if !stdio => api = next()?.to_string_lossy().parse()?,
                Some("--allow-remote") if !stdio => remote = true,
                Some("--token-file") if !stdio => token = Some(PathBuf::from(next()?)),
                Some("--help" | "-h") => {
                    println!("{USAGE}");
                    std::process::exit(0);
                }
                _ => return Err(format!("invalid option {arg:?}\n{USAGE}").into()),
            }
        }
        let project = project.ok_or(USAGE)?;
        for addr in listen.iter().chain([&api]) {
            check_bind(*addr, remote)?;
        }
        Ok(Self {
            project,
            create,
            stdio,
            api,
            listen,
            remote,
            token,
            policy,
        })
    }
}

fn check_bind(addr: SocketAddr, remote: bool) -> Result<()> {
    if !addr.ip().is_loopback() && !remote {
        return Err(format!("refusing {addr} without --allow-remote").into());
    }
    Ok(())
}

fn token(path: &Path) -> Result<String> {
    match create_token_file(path) {
        Ok(mut file) => {
            let value = hex::encode(rand::random::<[u8; 32]>());
            writeln!(file, "{value}")?;
            file.sync_all()?;
            Ok(value)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(path)?;
            if !meta.is_file()
                || meta.len() > 4096
                || !workbench_core::project::is_user_private(path)?
            {
                return Err("token file must be a private regular file (chmod 600 on Unix)".into());
            }
            let value = fs::read_to_string(path)?.trim().to_owned();
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_graphic()) {
                return Err("invalid bearer token".into());
            }
            Ok(value)
        }
        Err(e) => Err(e.into()),
    }
}

async fn shutdown() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! { result=tokio::signal::ctrl_c()=>result, _=term.recv()=>Ok(()) }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

async fn serve(args: Args, engine: EngineHandle) -> Result<()> {
    let tools = Tools::new(engine.clone(), args.policy);
    if args.stdio {
        return tokio::select! {r=mcp::stdio(&tools)=>r,r=shutdown()=>Ok(r?)};
    }
    let path = args.token.unwrap_or_else(|| {
        let mut path = engine.project_info().path.clone().into_os_string();
        path.push(".token");
        PathBuf::from(path)
    });
    let secret = token(&path)?;
    let socket = tokio::net::TcpListener::bind(args.api).await?;
    let specs = if args.listen.is_empty() {
        engine
            .settings()
            .listeners
            .into_iter()
            .filter(|s| s.auto_start)
            .collect()
    } else {
        args.listen
            .into_iter()
            .map(|bind| ListenerSpec {
                bind,
                allow_remote: args.remote,
                ..Default::default()
            })
            .collect::<Vec<_>>()
    };
    for spec in specs {
        check_bind(spec.bind, args.remote)?;
        let info = engine
            .start_listener(CaptureConfig::from_spec(&spec))
            .await??;
        eprintln!("Proxy listening on {}", info.bind_addr);
    }
    eprintln!(
        "API listening on {} (token file {})",
        socket.local_addr()?,
        path.display()
    );
    api::serve(socket, engine, tools, secret, args.remote).await
}

fn main() -> Result<()> {
    let args = Args::parse()?;
    // The engine owns its runtime. Start and retire it outside the API runtime.
    let mut core = WorkbenchCore::new();
    if args.create {
        core.create_project(&args.project)?;
    } else {
        core.open_project(&args.project)?;
    }
    let engine = core.engine()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = runtime.block_on(serve(args, engine));
    drop(runtime);
    core.close_project()?;
    result
}
