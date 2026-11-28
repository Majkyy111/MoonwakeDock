use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::windows::process::CommandExt,
    path::Path,
    process::Command,
};

const RULE: &str = "MoonwakeDock";
const NO_WINDOW: u32 = 0x0800_0000;

pub fn listen_address(port: u16, lan: bool) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(if lan { Ipv4Addr::UNSPECIFIED } else { Ipv4Addr::LOCALHOST }), port)
}

pub fn private(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => address.is_loopback() || address.is_private() || address.is_link_local(),
        IpAddr::V6(address) => match address.to_ipv4_mapped() {
            Some(mapped) => private(IpAddr::V4(mapped)),
            None => address.is_loopback() || address.segments()[0] & 0xfe00 == 0xfc00 || address.segments()[0] & 0xffc0 == 0xfe80,
        },
    }
}

fn rule_arguments(exe: &Path, port: u16, on: bool) -> String {
    if on {
        format!("advfirewall firewall add rule name={RULE} dir=in action=allow protocol=TCP localport={port} profile=private,domain program=\"{}\"", exe.display())
    } else {
        format!("advfirewall firewall delete rule name={RULE}")
    }
}

pub fn firewall_rule_exists() -> bool {
    Command::new("netsh").args(["advfirewall", "firewall", "show", "rule", &format!("name={RULE}")]).creation_flags(NO_WINDOW).output().is_ok_and(|shown| shown.status.success())
}

pub fn set_firewall_rule(exe: &Path, port: u16, on: bool) -> io::Result<()> {
    if on == firewall_rule_exists() {
        return Ok(());
    }
    let elevated = format!("Start-Process netsh -Verb RunAs -WindowStyle Hidden -Wait -ArgumentList '{}'", rule_arguments(exe, port, on).replace('\'', "''"));
    let ran = Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", &elevated]).creation_flags(NO_WINDOW).status()?;
    if ran.success() && on == firewall_rule_exists() { Ok(()) } else { Err(io::Error::other("the firewall rule was not changed (the Windows permission prompt was declined?)")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listens_on_loopback_unless_the_lan_is_allowed() {
        assert_eq!(listen_address(8870, false).to_string(), "127.0.0.1:8870");
        assert_eq!(listen_address(8870, true).to_string(), "0.0.0.0:8870");
    }

    #[test]
    fn private_means_this_pc_or_the_local_network() {
        for inside in ["127.0.0.1", "10.1.2.3", "172.16.0.1", "172.31.255.255", "192.168.1.4", "169.254.7.7", "::1", "fd12:3456::1", "fe80::1", "::ffff:192.168.1.4"] {
            assert!(private(inside.parse().unwrap()), "{inside} should count as private");
        }
        for outside in ["8.8.8.8", "172.32.0.1", "192.169.0.1", "100.64.0.1", "2001:4860:4860::8888", "::ffff:8.8.8.8", "0.0.0.0"] {
            assert!(!private(outside.parse().unwrap()), "{outside} should not count as private");
        }
    }

    #[test]
    fn firewall_commands_name_one_rule_for_this_exe_and_port() {
        let add = rule_arguments(Path::new(r"C:\Apps\Moonwake Dock\MoonwakeDock.exe"), 8870, true);
        assert_eq!(add, "advfirewall firewall add rule name=MoonwakeDock dir=in action=allow protocol=TCP localport=8870 profile=private,domain program=\"C:\\Apps\\Moonwake Dock\\MoonwakeDock.exe\"");
        assert_eq!(rule_arguments(Path::new("x"), 1, false), "advfirewall firewall delete rule name=MoonwakeDock");
    }
}
