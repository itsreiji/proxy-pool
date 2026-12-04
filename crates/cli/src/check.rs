use std::path::PathBuf;

use proxy_pool_core::config::Config;

use crate::Error;

#[derive(clap::Args)]
pub struct Args {
    /// Config file path
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
}

pub fn run(args: Args) -> Result<(), Error> {
    let path = crate::resolve_config_path(args.config)?;
    let config = Config::load(&path)
        .map_err(|error| Error::Message(format!("{}: {error}", path.display())))?;

    println!("config OK: {}", path.display());
    if config.proxy.http {
        println!("http {}", config.proxy.bind);
    }
    if config.proxy.https {
        println!("https {}", config.proxy.bind);
    }
    if config.proxy.socks5 {
        println!("socks5 {}", config.proxy.bind);
    }
    println!("pool endpoints: 0");
    println!("proxy bind: {}", config.proxy.bind);
    println!("web bind: {}", config.web.bind);
    if config.relay.enabled {
        println!("relay: {} (tunnel)", config.relay.url);
    } else {
        println!("relay: disabled");
    }
    Ok(())
}
