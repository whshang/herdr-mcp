//! Cross-device `hm attach` client over tailnet direct (H1-A3 observer & H1-A4 writer).
//! Acquires direct endpoint/token, upgrades `POST /attach/stream`, and runs
//! `hm_attach::run_attached_tcp_stream` over the upgraded TCP stream.

#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

#[cfg(unix)]
use crate::hm::ResolvedInventoryDevice;
use crate::hm::{
    HmLocalCoreContext, HmResponse, OutputFormat, ResolvedDeviceSelector,
    attach_remote_audit_metadata, project_tool_response, resolve_enrolled_target_device,
    route_evidence_json, source_device_json,
};
use crate::hm_attach::{AttachError, AttachIo, CoreAttachTarget};
#[cfg(unix)]
use crate::hm_attach::{
    AttachSessionOutcome, FrameDecoder, build_attach_success_response, check_writer_readonly,
    query_tty_size, run_attached_tcp_stream,
};
#[cfg(unix)]
use crate::mcp_http::tailnet_attach::{
    ATTACH_DEFAULT_CREDIT_WINDOW, ATTACH_HEADER_SESSION, ATTACH_STREAM_PATH,
    ATTACH_UPGRADE_PROTOCOL, find_http_head_end, parse_http_head,
};
#[cfg(unix)]
use crate::mcp_stdio_shim::{
    self as shim, CrossDeviceClientConfig, CrossDeviceTailnetRouter, DirectAttachEndpoint,
    RemoteRouteEvidence, RemoteTransportRoute,
};
#[cfg(unix)]
use base64::Engine as _;
#[cfg(unix)]
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
#[cfg(unix)]
use serde_json::{Value, json};
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
const IO_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(unix)]
const MAX_HDR_BYTES: usize = 32 * 1024;
#[cfg(unix)]
const MAX_ERR_BODY: usize = 64 * 1024;

#[cfg(unix)]
fn inv(m: &str) -> AttachError {
    AttachError::new("invalid_runtime_response", m)
}
#[cfg(unix)]
fn tr(m: impl Into<String>) -> AttachError {
    AttachError::new("transport_error", m)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_remote_attach(
    sel: &ResolvedDeviceSelector,
    target: &CoreAttachTarget,
    write: bool,
    allow_submit: bool,
    allow_interrupt: bool,
    history: u64,
    exp_gen: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
    io: AttachIo<'_>,
) -> HmResponse {
    let canon = format!("{}/{}", sel.normalized_device, target.raw());
    #[cfg(not(unix))]
    {
        let _ = (
            write,
            allow_submit,
            allow_interrupt,
            history,
            exp_gen,
            ctx,
            io,
        );
        AttachError::new("unsupported_platform", "cross-device attach requires Unix")
            .into_response(Some(&canon), fmt)
    }
    #[cfg(unix)]
    {
        let t_raw = Some(target.raw());
        let (cfg, dev) = match resolve_enrolled_target_device(
            "attach", sel, t_raw, "core", None, &canon, fmt, ctx,
        ) {
            Ok(r) => r,
            Err(resp) => return resp,
        };
        let aud = format!("{}/core:{}", dev.device_id, target.core_address());
        let wf = (write, allow_submit, allow_interrupt);
        if write && let Err(err) = check_writer_readonly() {
            return err_resp(cfg, sel, &dev, &aud, wf, err, None, None, fmt);
        }
        let ep_res = if let Some((port, token)) = ctx.daemon_pool_endpoint() {
            match crate::cross_device_pool::DaemonCrossDeviceClient::acquire_attach_endpoint(
                port,
                token,
                &ctx.local_instance,
                &cfg.source_device_id,
                &dev.device_id,
            ) {
                Ok(ep) => Ok(ep),
                Err(crate::cross_device_pool::DaemonProxyError::Unavailable(_)) => {
                    if let Some(sh) = ctx.cross_device_tailnet.as_ref() {
                        shim::acquire_direct_attach_endpoint(
                            cfg,
                            &mut sh.borrow_mut(),
                            &dev.device_id,
                        )
                    } else {
                        let mut rtr = CrossDeviceTailnetRouter::new_production();
                        shim::acquire_direct_attach_endpoint(cfg, &mut rtr, &dev.device_id)
                    }
                }
                Err(crate::cross_device_pool::DaemonProxyError::RemoteFailure(err)) => Err(err),
            }
        } else if let Some(sh) = ctx.cross_device_tailnet.as_ref() {
            shim::acquire_direct_attach_endpoint(cfg, &mut sh.borrow_mut(), &dev.device_id)
        } else {
            let mut rtr = CrossDeviceTailnetRouter::new_production();
            shim::acquire_direct_attach_endpoint(cfg, &mut rtr, &dev.device_id)
        };
        let ep = match ep_res {
            Ok(ep) => ep,
            Err(e) => {
                let err = AttachError::new(e.code, e.message)
                    .with_delivery_state(e.delivery_state)
                    .with_next_step("Ensure Tailscale is online and the target host is reachable over tailnet direct.");
                return err_resp(cfg, sel, &dev, &aud, wf, err, None, None, fmt);
            }
        };
        let sz = query_tty_size(io.tty_fd);
        let mut pgen = None;
        let opened = open_stream(cfg, &dev, target, wf, history, exp_gen, sz, &ep, &mut pgen);
        let route = RemoteRouteEvidence {
            transport: RemoteTransportRoute::TailnetDirect,
            fallback_from_tailnet: false,
            peer_instance: None,
            peer_runtime_generation: pgen,
        };
        match opened {
            Ok((s, dec, mut out)) => match run_attached_tcp_stream(s, dec, &mut out, io) {
                Ok(()) => {
                    let m = |v: &mut Value| attach_remote_audit_metadata(v, cfg, sel, &dev, &route);
                    build_attach_success_response(&out, &aud, "tailnet_direct", Some(&m), fmt)
                }
                Err(e) => err_resp(cfg, sel, &dev, &aud, wf, e, Some(&out), Some(&route), fmt),
            },
            Err(e) => err_resp(cfg, sel, &dev, &aud, wf, e, None, Some(&route), fmt),
        }
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn open_stream(
    cfg: &CrossDeviceClientConfig,
    dev: &ResolvedInventoryDevice,
    target: &CoreAttachTarget,
    (write, allow_submit, allow_interrupt): (bool, bool, bool),
    history: u64,
    exp_gen: Option<&str>,
    (cols, rows): (u16, u16),
    ep: &DirectAttachEndpoint,
    peer_gen: &mut Option<String>,
) -> Result<(TcpStream, FrameDecoder, AttachSessionOutcome), AttachError> {
    let hs = json!({
        "target_device_id": dev.device_id, "terminal": target.core_address(),
        "core_ref": target.parsed_ref().map(|_| target.raw()), "expected_generation": exp_gen,
        "observe": !write, "write": write, "allow_submit": write && allow_submit,
        "allow_interrupt": write && allow_interrupt, "history": history,
        "cols": cols, "rows": rows, "initial_credit_bytes": ATTACH_DEFAULT_CREDIT_WINDOW,
    });
    let body =
        serde_json::to_vec(&hs).map_err(|e| AttachError::new("internal_error", format!("{e}")))?;

    let addr = ep
        .dial_addr
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next());
    let addr = addr.ok_or_else(|| tr("cannot resolve tailnet attach addr"))?;
    let mut s = TcpStream::connect_timeout(&addr, IO_TIMEOUT).map_err(|e| tr(format!("{e}")))?;
    let _ = s.set_nodelay(true);
    let _ = s.set_read_timeout(Some(IO_TIMEOUT));
    let _ = s.set_write_timeout(Some(IO_TIMEOUT));

    let gh = dev
        .runtime_generation
        .as_deref()
        .map_or(String::new(), |g| {
            format!("x-herdr-expected-runtime-generation: {g}\r\n")
        });
    let host = &ep.canonical_host;
    let tok = ep.direct_token();
    let blen = body.len();
    let head = format!(
        "POST {ATTACH_STREAM_PATH} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {tok}\r\nConnection: Upgrade\r\nUpgrade: {ATTACH_UPGRADE_PROTOCOL}\r\nContent-Type: application/json\r\n{gh}Content-Length: {blen}\r\n\r\n"
    );
    s.write_all(head.as_bytes())
        .and_then(|_| s.write_all(&body))
        .and_then(|_| s.flush())
        .map_err(|e| tr(format!("upgrade write: {e}")))?;

    let (mut buf, mut tmp) = (Vec::with_capacity(2048), [0u8; 2048]);
    let (end, sep) = loop {
        if let Some(pos) = find_http_head_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HDR_BYTES {
            return Err(inv("headers too large"));
        }
        match s.read(&mut tmp) {
            Ok(0) => return Err(tr("closed during upgrade")),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(tr(format!("upgrade read: {e}"))),
        }
    };
    let (first, h) = parse_http_head(&buf[..end]).map_err(inv)?;
    let st: u16 = first
        .split_whitespace()
        .nth(1)
        .and_then(|x| x.parse().ok())
        .unwrap_or(0);
    if st == 0 {
        return Err(inv("bad HTTP status line"));
    }
    let leftover = buf[end + sep..].to_vec();
    let hdr = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
    *peer_gen = hdr("x-herdr-runtime-generation").map(str::to_owned);

    if st != 101 {
        let mut raw = leftover;
        let cl = hdr("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(MAX_ERR_BODY);
        if let Some(rem) = cl
            .min(MAX_ERR_BODY)
            .checked_sub(raw.len())
            .filter(|&n| n > 0)
        {
            let _ = Read::by_ref(&mut s).take(rem as u64).read_to_end(&mut raw);
        }
        let v = serde_json::from_slice::<Value>(&raw).unwrap_or(Value::Null);
        let msg = v["message"]
            .as_str()
            .map_or_else(|| format!("refused (HTTP {st})"), str::to_owned);
        let code = v["code"].as_str().unwrap_or("tailnet_attach_refused");
        let id = |k: &str| v[k].as_str().map(str::to_owned);
        let mut err = AttachError::new(code, msg).with_identity(
            id("endpoint_identity"),
            id("endpoint_generation"),
            id("object_generation"),
        );
        if v["delivery_state"].as_str() == Some("unknown") {
            err = err.with_delivery_state("unknown");
        }
        if let Some(step) = id("next_step") {
            err = err.with_next_step(step);
        }
        return Err(err);
    }
    if !hdr("upgrade").is_some_and(|v| v.eq_ignore_ascii_case(ATTACH_UPGRADE_PROTOCOL)) {
        return Err(inv("101 missing Upgrade header"));
    }
    let m: Value = hdr(ATTACH_HEADER_SESSION)
        .and_then(|b| URL_SAFE_NO_PAD.decode(b.as_bytes()).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or_else(|| inv("101 malformed session metadata"))?;
    let gs = |k: &str| m[k].as_str().unwrap_or("").to_owned();
    let ch = m["channel"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    let sid = gs("stream_id");
    let bad_id = sid.is_empty()
        || ch == 0
        || m["target_device_id"] != dev.device_id
        || m["caller_device_id"] != cfg.source_device_id;
    if bad_id {
        return Err(inv("session metadata identity mismatch"));
    }
    let receipt_op_id = m["creation_receipt_op_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if write && (m["write"].as_bool() != Some(true) || receipt_op_id.is_none()) {
        return Err(inv("101 session metadata did not confirm writer admission"));
    }
    let ep_id = gs("endpoint_identity");
    let ep_gen = gs("endpoint_generation");
    let obj_gen = gs("object_generation");
    let addr_s = gs("address");
    if let Some(r) = target.parsed_ref() {
        let want = format!("{}:{}:{}", r.endpoint_identity, r.address, r.created_ms);
        let ep_gen_mismatch = write && ep_gen != r.endpoint_generation;
        if ep_id != r.endpoint_identity || addr_s != r.address || obj_gen != want || ep_gen_mismatch
        {
            return Err(AttachError::new(
                "stale_generation",
                "remote generation mismatch",
            ));
        }
    }
    s.set_nonblocking(true)
        .map_err(|e| AttachError::new("stream_interrupted", format!("non-blocking: {e}")))?;

    let mut dec = FrameDecoder::default();
    if !leftover.is_empty() {
        dec.push(&leftover);
    }
    let mut o = AttachSessionOutcome::default();
    o.address = addr_s;
    o.write_mode = write;
    o.allow_submit = write && allow_submit;
    o.allow_interrupt = write && allow_interrupt;
    o.stream_id = Some(sid);
    o.creation_receipt_op_id = receipt_op_id;
    o.endpoint_identity = ep_id;
    o.endpoint_generation = ep_gen;
    o.object_generation = obj_gen;
    o.terminal_ref = gs("terminal_ref");
    o.channel = ch;
    o.history_requested = history;
    o.remote_cols = m["remote_cols"].as_u64().unwrap_or(0) as u16;
    o.remote_rows = m["remote_rows"].as_u64().unwrap_or(0) as u16;
    o.local_cols = cols;
    o.local_rows = rows;
    o.resize_notifications = m["resize_notifications"].as_bool().unwrap_or(false);
    o.screen = gs("screen");
    Ok((s, dec, o))
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn err_resp(
    cfg: &CrossDeviceClientConfig,
    sel: &ResolvedDeviceSelector,
    dev: &ResolvedInventoryDevice,
    aud: &str,
    (write, allow_submit, allow_interrupt): (bool, bool, bool),
    err: AttachError,
    o: Option<&AttachSessionOutcome>,
    route: Option<&RemoteRouteEvidence>,
    fmt: OutputFormat,
) -> HmResponse {
    let i = *err.0;
    let mode = if write { "write" } else { "observe" };
    let mut raw = json!({
        "ok": false, "code": i.code, "runtime": "core", "delivery_state": i.delivery_state,
        "retryable": false, "fallback_allowed": false, "message": i.message,
        "data": {
            "transport": "tailnet_direct", "mode": mode, "observe": !write, "write": write,
            "allow_submit": write && allow_submit, "allow_interrupt": write && allow_interrupt,
            "stream_id": o.and_then(|x| x.stream_id.clone()),
            "creation_receipt_op_id": o.and_then(|x| x.creation_receipt_op_id.clone()),
            "lease_released": o.is_some_and(|x| x.lease_released),
            "output_frames": o.map_or(0, |x| x.output_frames),
            "output_bytes": o.map_or(0, |x| x.output_bytes),
            "input_frames": o.map_or(0, |x| x.input_frames),
            "input_bytes": o.map_or(0, |x| x.input_bytes),
            "writer_resize_frames": o.map_or(0, |x| x.writer_resize_frames),
            "input_replayed": false,
            "terminal_killed": false, "output_continuity": "not_guaranteed",
        }
    });
    if let Some(obj) = raw.as_object_mut() {
        let p = |a: Option<String>, f: fn(&AttachSessionOutcome) -> &str| {
            a.or_else(|| o.map(|x| f(x).into()))
        };
        let ep_id = p(i.endpoint_identity, |x| &x.endpoint_identity);
        let ep_g = p(i.endpoint_generation, |x| &x.endpoint_generation);
        let obj_g = p(i.object_generation, |x| &x.object_generation);
        for (k, v) in [
            ("next_step", i.next_step),
            ("endpoint_identity", ep_id),
            ("endpoint_generation", ep_g),
            ("object_generation", obj_g),
        ] {
            if let Some(val) = v {
                obj.insert(k.into(), Value::String(val));
            }
        }
    }
    if let Some(data) = raw.get_mut("data") {
        if let Some(r) = route {
            attach_remote_audit_metadata(data, cfg, sel, dev, r);
        } else if let Some(d) = data.as_object_mut() {
            d.insert("source_device".into(), source_device_json(cfg));
            d.insert("target_device".into(), dev.target_device_json(sel, None));
            d.insert("route".into(), route_evidence_json(None));
        }
    }
    project_tool_response("attach", Some(aud), raw, fmt)
}
