use ntrip_caster::config::{hash_password, Config};
use std::path::PathBuf;

const USAGE: &str = "usage:
  ntrip-caster run --config <file>
  ntrip-caster check-config --config <file>
  ntrip-caster hash-password        (reads the password from stdin)";

fn config_arg(args: &[String]) -> Result<PathBuf, String> {
    match args.iter().position(|a| a == "--config") {
        Some(i) => args.get(i + 1).map(PathBuf::from).ok_or_else(|| "--config needs a file".into()),
        None => Err("missing --config <file>".into()),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("run") => run(&args),
        Some("check-config") => config_arg(&args).and_then(|p| Config::load(&p)).map(|c| {
            println!("config OK: {} base(s), {} local rover(s), Django login {}", c.bases.len(), c.rovers.len(),
                if c.django.is_some() { "on" } else { "off" });
        }),
        Some("hash-password") => {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).map_err(|e| e.to_string()).and_then(|_| {
                let pw = line.trim_end_matches(['\r', '\n']);
                if pw.is_empty() {
                    return Err("empty password".into());
                }
                println!("{}", hash_password(pw));
                Ok(())
            })
        }
        _ => Err(USAGE.into()),
    };
    if let Err(e) = code {
        eprintln!("{e}");
        std::process::exit(2);
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let config = Config::load(&config_arg(args)?)?;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(async {
        let r = ntrip_caster::start(config).await.map_err(|e| format!("cannot start: {e}"))?;
        eprintln!("NTRIP on {:?}, status page on {}", r.ntrip_addrs, r.web_addr);
        tokio::signal::ctrl_c().await.map_err(|e| e.to_string())?;
        r.hub.event("", "caster_stopped", "");
        Ok(())
    })
}
