//! UPnP port forwarding (IGD): find the router with SSDP, read its device
//! description and ask its WAN connection service to forward our listening
//! port. Routers without UPnP are asked with NAT-PMP instead. Everything
//! here talks to the local network only.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};

use crate::torrent::Ctx;

const SSDP: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 1900);
const SEARCH_TARGETS: [&str; 3] = [
    "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
    "urn:schemas-upnp-org:device:InternetGatewayDevice:2",
    "upnp:rootdevice",
];
/// Mappings are leased, so a crash never leaves a port open for good.
const LEASE_SECS: u32 = 3600;
const RENEW: Duration = Duration::from_secs(20 * 60);
const RETRY: Duration = Duration::from_secs(5 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Where port forwarding stands, for status displays.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PortForward {
    /// Turned off in the settings.
    #[default]
    Off,
    Searching,
    /// The router forwards the listening port to us.
    /// `method` is "UPnP" or "NAT-PMP".
    Mapped { external_ip: Option<IpAddr>, method: &'static str },
    /// No router answered, or it refused; retried periodically.
    Failed(String),
}

/// A router's WAN connection service.
#[derive(Debug, Clone)]
pub struct Gateway {
    control_url: reqwest::Url,
    service: String,
    /// Our address on the network the router answered on.
    local_ip: Ipv4Addr,
}

impl Gateway {
    /// Find a gateway on the local network; takes about two seconds when there is none.
    pub async fn discover(http: &reqwest::Client) -> Result<Gateway, String> {
        for (location, local_ip) in search().await {
            if let Ok(gw) = Gateway::from_location(http, &location, local_ip).await {
                return Ok(gw);
            }
        }
        Err("no UPnP router found".into())
    }

    /// Read the device description at `location` and pick its WAN service.
    pub async fn from_location(http: &reqwest::Client, location: &str, local_ip: Ipv4Addr) -> Result<Gateway, String> {
        let base = reqwest::Url::parse(location).map_err(|e| e.to_string())?;
        let xml = http
            .get(base.clone())
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .text()
            .await
            .map_err(|e| e.to_string())?;
        let (service, control) = wan_service(&xml).ok_or("router has no WAN connection service")?;
        let control_url = base.join(&control).map_err(|e| e.to_string())?;
        Ok(Gateway { control_url, service, local_ip })
    }

    pub fn control_url(&self) -> &str {
        self.control_url.as_str()
    }

    async fn soap(&self, http: &reqwest::Client, action: &str, args: &[(&str, String)]) -> Result<String, String> {
        let mut body = format!(
            "<?xml version=\"1.0\"?>\r\n<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action} xmlns:u=\"{}\">",
            self.service
        );
        for (name, value) in args {
            body.push_str(&format!("<{name}>{}</{name}>", escape(value)));
        }
        body.push_str(&format!("</u:{action}></s:Body></s:Envelope>\r\n"));
        let resp = http
            .post(self.control_url.clone())
            .timeout(REQUEST_TIMEOUT)
            .header("Content-Type", "text/xml; charset=\"utf-8\"")
            .header("SOAPAction", format!("\"{}#{action}\"", self.service))
            .body(body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let ok = resp.status().is_success();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if ok {
            return Ok(text);
        }
        let code = tag(&text, "errorCode").unwrap_or_default();
        let what = tag(&text, "errorDescription").unwrap_or_default();
        Err(format!("router refused {action}: {code} {what}").trim_end().to_string())
    }

    /// The router's public address, if it tells.
    pub async fn external_ip(&self, http: &reqwest::Client) -> Option<IpAddr> {
        let text = self.soap(http, "GetExternalIPAddress", &[]).await.ok()?;
        tag(&text, "NewExternalIPAddress")?.parse().ok()
    }

    /// Forward `port` (same number outside and in) to this machine.
    /// `protocol` is "TCP" or "UDP".
    pub async fn add_mapping(&self, http: &reqwest::Client, protocol: &str, port: u16) -> Result<(), String> {
        let args = |lease: u32| {
            [
                ("NewRemoteHost", String::new()),
                ("NewExternalPort", port.to_string()),
                ("NewProtocol", protocol.to_string()),
                ("NewInternalPort", port.to_string()),
                ("NewInternalClient", self.local_ip.to_string()),
                ("NewEnabled", "1".to_string()),
                ("NewPortMappingDescription", "Ferrite".to_string()),
                ("NewLeaseDuration", lease.to_string()),
            ]
        };
        match self.soap(http, "AddPortMapping", &args(LEASE_SECS)).await {
            // 725: the router only does permanent mappings.
            Err(e) if e.contains(" 725") => self.soap(http, "AddPortMapping", &args(0)).await.map(drop),
            other => other.map(drop),
        }
    }

    pub async fn delete_mapping(&self, http: &reqwest::Client, protocol: &str, port: u16) -> Result<(), String> {
        let args = [
            ("NewRemoteHost", String::new()),
            ("NewExternalPort", port.to_string()),
            ("NewProtocol", protocol.to_string()),
        ];
        self.soap(http, "DeletePortMapping", &args).await.map(drop)
    }
}

/// Look for a UPnP router without changing anything on it: returns its
/// control URL and the public address it reports. For diagnostics.
pub async fn probe() -> Result<(String, Option<IpAddr>), String> {
    let http = reqwest::Client::new();
    let gw = Gateway::discover(&http).await?;
    let ip = gw.external_ip(&http).await;
    Ok((gw.control_url().to_string(), ip))
}

/// Send SSDP searches and collect (description URL, our address) answers.
async fn search() -> Vec<(String, Ipv4Addr)> {
    // Multicast leaves through the interface the socket is bound to, so
    // prefer the one that carries the default route (no packet is sent to
    // find it); machines with VPN or virtual adapters need this.
    let mut binds = Vec::new();
    if let Ok(probe) = std::net::UdpSocket::bind(("0.0.0.0", 0)) {
        if let (Ok(()), Ok(SocketAddr::V4(a))) = (probe.connect(("192.0.2.1", 9)), probe.local_addr()) {
            if !a.ip().is_unspecified() && !a.ip().is_loopback() {
                binds.push(*a.ip());
            }
        }
    }
    binds.push(Ipv4Addr::UNSPECIFIED);

    let mut found: Vec<(String, Ipv4Addr)> = Vec::new();
    for bind in binds {
        let Ok(sock) = UdpSocket::bind((bind, 0)).await else { continue };
        for st in SEARCH_TARGETS {
            let msg = format!(
                "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {st}\r\n\r\n"
            );
            let _ = sock.send_to(msg.as_bytes(), SSDP).await;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut buf = [0u8; 2048];
        while let Ok(Ok((n, from))) = timeout(deadline.saturating_duration_since(Instant::now()), sock.recv_from(&mut buf)).await {
            let text = String::from_utf8_lossy(&buf[..n]);
            let Some(location) = header(&text, "location") else { continue };
            if found.iter().any(|(l, _)| *l == location) {
                continue;
            }
            // Our address as the router sees it: the route towards the responder.
            let local = match bind.is_unspecified() {
                false => Some(bind),
                true => std::net::UdpSocket::bind(("0.0.0.0", 0)).ok().and_then(|s| {
                    s.connect(from).ok()?;
                    match s.local_addr().ok()? {
                        SocketAddr::V4(a) => Some(*a.ip()),
                        _ => None,
                    }
                }),
            };
            if let Some(local) = local {
                found.push((location, local));
            }
        }
        if !found.is_empty() {
            break;
        }
    }
    found
}

fn header(response: &str, name: &str) -> Option<String> {
    response.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_string())
    })
}

/// Text of the first `<name>` element, ignoring any namespace prefix on the
/// closing side being absent (routers emit plain tags here).
fn tag(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&format!("</{name}>"))? + start;
    Some(xml[start..end].trim().to_string())
}

/// (service type, control URL) of the WAN IP or PPP connection service.
fn wan_service(xml: &str) -> Option<(String, String)> {
    let mut rest = xml;
    let mut ppp = None;
    while let Some(start) = rest.find("<service>") {
        let block = &rest[start..];
        let end = block.find("</service>")?;
        let (block, after) = block.split_at(end);
        rest = after;
        let (Some(kind), Some(control)) = (tag(block, "serviceType"), tag(block, "controlURL")) else { continue };
        if kind.contains(":WANIPConnection:") {
            return Some((kind, control));
        }
        if kind.contains(":WANPPPConnection:") {
            ppp.get_or_insert((kind, control));
        }
    }
    ppp
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Keep the listening port forwarded while the setting is on. Ends (and
/// removes the mapping) when `stop` fires.
pub(crate) async fn run(ctx: Arc<Ctx>, udp_port: Option<u16>, mut stop: watch::Receiver<bool>) {
    let set = |status: PortForward| *ctx.port_forward.lock().unwrap() = status;
    let mut gateway: Option<Gateway> = None;
    // The router NAT-PMP worked with, while that is what holds the mapping.
    let mut pmp: Option<SocketAddr> = None;
    let mut mapped = false;
    let mut next_try = Instant::now();
    loop {
        // A forwarded port invites connections that bypass the proxy.
        let enabled = ctx.live.upnp.load(Ordering::Relaxed) && !ctx.live.proxy_only() && !*stop.borrow();
        if enabled && Instant::now() >= next_try {
            if !mapped {
                set(PortForward::Searching);
            }
            let upnp = async {
                // Stay with NAT-PMP once it is what works here.
                if pmp.is_some() {
                    return Err(String::new());
                }
                let gw = match &gateway {
                    Some(gw) => gw.clone(),
                    None => Gateway::discover(&ctx.http).await?,
                };
                gw.add_mapping(&ctx.http, "TCP", ctx.port).await?;
                if let Some(udp) = udp_port {
                    // The DHT works without it, just less well; not fatal.
                    let _ = gw.add_mapping(&ctx.http, "UDP", udp).await;
                }
                let external_ip = gw.external_ip(&ctx.http).await;
                Ok::<_, String>((gw, external_ip))
            }
            .await;
            match upnp {
                Ok((gw, external_ip)) => {
                    gateway = Some(gw);
                    mapped = true;
                    next_try = Instant::now() + RENEW;
                    set(PortForward::Mapped { external_ip, method: "UPnP" });
                }
                Err(upnp_error) => {
                    // The router may have changed; look for it afresh next time.
                    gateway = None;
                    let candidates = match pmp {
                        Some(known) => vec![known],
                        None => crate::natpmp::gateways().into_iter().map(|ip| SocketAddr::new(ip.into(), crate::natpmp::PORT)).collect(),
                    };
                    match map_with_natpmp(&candidates, ctx.port, udp_port).await {
                        Ok((router, external_ip)) => {
                            pmp = Some(router);
                            mapped = true;
                            next_try = Instant::now() + RENEW;
                            set(PortForward::Mapped { external_ip, method: "NAT-PMP" });
                        }
                        Err(pmp_error) => {
                            pmp = None;
                            mapped = false;
                            next_try = Instant::now() + RETRY;
                            let upnp_error = if upnp_error.is_empty() { String::new() } else { format!("{upnp_error}; ") };
                            set(PortForward::Failed(format!("{upnp_error}NAT-PMP: {pmp_error}")));
                        }
                    }
                }
            }
        }
        if !enabled {
            if let (true, Some(gw)) = (mapped, &gateway) {
                let _ = gw.delete_mapping(&ctx.http, "TCP", ctx.port).await;
                if let Some(udp) = udp_port {
                    let _ = gw.delete_mapping(&ctx.http, "UDP", udp).await;
                }
            }
            if let (true, Some(router)) = (mapped, pmp.take()) {
                let _ = crate::natpmp::delete_mapping(router, true, ctx.port).await;
                if let Some(udp) = udp_port {
                    let _ = crate::natpmp::delete_mapping(router, false, udp).await;
                }
            }
            mapped = false;
            next_try = Instant::now();
            set(PortForward::Off);
            if *stop.borrow() {
                return;
            }
        }
        tokio::select! {
            _ = sleep(Duration::from_secs(2)) => {}
            r = stop.changed() => {
                if r.is_err() {
                    return;
                }
            }
        }
    }
}

/// Ask each candidate router in turn to forward the ports with NAT-PMP.
async fn map_with_natpmp(candidates: &[SocketAddr], port: u16, udp_port: Option<u16>) -> Result<(SocketAddr, Option<IpAddr>), String> {
    let mut last = "no router found".to_string();
    for &router in candidates {
        match crate::natpmp::add_mapping(router, true, port, LEASE_SECS).await {
            Ok(()) => {
                if let Some(udp) = udp_port {
                    // As with UPnP: the DHT works without it, just less well.
                    let _ = crate::natpmp::add_mapping(router, false, udp, LEASE_SECS).await;
                }
                return Ok((router, crate::natpmp::external_ip(router).await.ok()));
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const DESCRIPTION: &str = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0"><device>
 <deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType>
 <serviceList><service>
   <serviceType>urn:schemas-upnp-org:service:Layer3Forwarding:1</serviceType>
   <controlURL>/ctl/L3F</controlURL>
 </service></serviceList>
 <deviceList><device><deviceList><device><serviceList><service>
   <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
   <serviceId>urn:upnp-org:serviceId:WANIPConn1</serviceId>
   <controlURL>/ctl/IPConn</controlURL>
 </service></serviceList></device></deviceList></device></deviceList>
</device></root>"#;

    /// A router that only grants permanent leases, recording every SOAP call.
    async fn fake_router(log: Arc<Mutex<Vec<String>>>) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { return };
                let log = log.clone();
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut buf = [0u8; 4096];
                    loop {
                        let n = s.read(&mut buf).await.unwrap_or(0);
                        req.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&req).into_owned();
                        let Some(head_end) = text.find("\r\n\r\n") else {
                            if n == 0 { return } else { continue }
                        };
                        let len: usize = header(&text[..head_end], "content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
                        if req.len() < head_end + 4 + len && n != 0 {
                            continue;
                        }
                        let (status, body) = if text.starts_with("GET /desc.xml") {
                            ("200 OK", DESCRIPTION.to_string())
                        } else if text.starts_with("POST /ctl/IPConn") {
                            let action = header(&text[..head_end], "soapaction").unwrap_or_default();
                            let action = action.trim_matches('"').rsplit('#').next().unwrap().to_string();
                            let lease = tag(&text, "NewLeaseDuration").unwrap_or_default();
                            log.lock().unwrap().push(format!(
                                "{action} {} {} {} {lease}",
                                tag(&text, "NewProtocol").unwrap_or_default(),
                                tag(&text, "NewExternalPort").unwrap_or_default(),
                                tag(&text, "NewInternalClient").unwrap_or_default(),
                            ).trim().to_string());
                            if action == "AddPortMapping" && lease != "0" {
                                ("500 Internal Server Error", "<s:Fault><errorCode>725</errorCode><errorDescription>OnlyPermanentLeasesSupported</errorDescription></s:Fault>".to_string())
                            } else if action == "GetExternalIPAddress" {
                                ("200 OK", "<NewExternalIPAddress>203.0.113.7</NewExternalIPAddress>".to_string())
                            } else {
                                ("200 OK", String::new())
                            }
                        } else {
                            ("404 Not Found", String::new())
                        };
                        let resp = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        let _ = s.write_all(resp.as_bytes()).await;
                        return;
                    }
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn maps_through_a_gateway() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let port = fake_router(log.clone()).await;
        let http = reqwest::Client::new();
        let local = Ipv4Addr::new(192, 168, 1, 50);
        let gw = Gateway::from_location(&http, &format!("http://127.0.0.1:{port}/desc.xml"), local).await.unwrap();
        assert_eq!(gw.control_url(), format!("http://127.0.0.1:{port}/ctl/IPConn"));

        gw.add_mapping(&http, "TCP", 13003).await.unwrap();
        assert_eq!(gw.external_ip(&http).await, Some("203.0.113.7".parse().unwrap()));
        gw.delete_mapping(&http, "TCP", 13003).await.unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            [
                "AddPortMapping TCP 13003 192.168.1.50 3600",
                // Refused with 725, so it falls back to a permanent mapping.
                "AddPortMapping TCP 13003 192.168.1.50 0",
                "GetExternalIPAddress",
                "DeletePortMapping TCP 13003",
            ]
        );
    }

    #[test]
    fn parses_descriptions_and_headers() {
        assert_eq!(
            wan_service(DESCRIPTION),
            Some(("urn:schemas-upnp-org:service:WANIPConnection:1".into(), "/ctl/IPConn".into()))
        );
        assert_eq!(wan_service("<service><serviceType>x</serviceType><controlURL>/y</controlURL></service>"), None);
        let resp = "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\nLocation: http://192.168.1.1:5000/rootDesc.xml\r\n\r\n";
        assert_eq!(header(resp, "LOCATION").as_deref(), Some("http://192.168.1.1:5000/rootDesc.xml"));
    }
}
