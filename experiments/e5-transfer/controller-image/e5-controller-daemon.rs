use evoremote_controller::daemon::{DaemonConfig, RunningDaemon};
use evoremote_protocol::{DeviceId, TenantId, UserId};
use std::net::SocketAddr;
use std::time::Duration;

fn env_or(name: &str, fallback: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| fallback.to_owned())
}

fn main() {
    let bind: SocketAddr = env_or("CONTROLLER_BIND", "0.0.0.0:18443")
        .parse()
        .expect("CONTROLLER_BIND must be host:port");
    let data_path = env_or("CONTROLLER_DATA", "/data/authority.json");
    let token = env_or("CONTROLLER_DEVICE_TOKEN", "device-token-e5-transfer");
    let pairing = env_or("CONTROLLER_PAIRING_TOKEN", "pairing-token-e5-transfer");
    let tenant = TenantId::try_from(env_or("CONTROLLER_TENANT", "tenant-e5"))
        .expect("CONTROLLER_TENANT");
    let device = DeviceId::try_from(env_or("CONTROLLER_DEVICE", "device-e5"))
        .expect("CONTROLLER_DEVICE");
    let user = UserId::try_from(env_or("CONTROLLER_USER", "user-e5"))
        .expect("CONTROLLER_USER");
    let mut config = DaemonConfig::new(bind, data_path);
    if !bind.ip().is_loopback() {
        config = config.allow_non_loopback();
    }
    config.add_device_token(token, tenant.clone(), device, user);
    config.add_pairing_token(pairing, tenant);
    let daemon = RunningDaemon::start(config).expect("start E2 controller daemon");
    println!("{}", daemon.base_url());
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}
