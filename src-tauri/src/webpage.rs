//! Web ページ（URL）を取得して Markdown にする。設計書: `~/Git/Spec/MrMarkdown/url-import/design.md`。
//!
//! - **本人が URL を入れたときだけ**取りに行く。Cookie・認可情報は送らない。User-Agent にアプリ名・版を入れない。
//! - `http` / `https` だけ。**接続先の IP が公開アドレスでなければ断る**（`localhost`・私設・リンクローカル・CGNAT など）。
//!   リダイレクトは自分で 1 回ずつ追い、**そのたびに名前を引き直して検査し、検査した IP へ固定して接続する**
//!   （検査のあとで DNS の答えが変わっても、別の宛先へは行かない）。
//! - 本文は 10 MB まで・20 秒まで。超えたら理由を返す。画像は取りに行かない（URL のまま残す）。
//! - 結果は、取得元・転送先・文字コードの注記（`> [!NOTE]`）つきの Markdown。

use crate::tabular::{callout, Lang};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::time::Duration;
use url::{Host, Url};

/// URL として読めない・`http`/`https` でない・認証情報つき。
pub const BAD_URL: &str = "bad-url";
/// 接続先が公開アドレスではない（`localhost`・私設・リンクローカルなど）。
pub const BLOCKED: &str = "blocked-address";
/// HTML ではない（PDF・画像など）。
pub const NOT_HTML: &str = "not-html";
/// 上限（`MAX_BYTES`）を超えた。
pub const TOO_LARGE: &str = "too-large";
pub const TOO_MANY_REDIRECTS: &str = "too-many-redirects";
/// 取得はできたが、本文が空（JavaScript で描くページなど）。
pub const NO_BODY: &str = "no-body";
pub const TIMEOUT: &str = "timeout";
// ほかに `http-status:<番号>` と `fetch-failed:<理由>`。

const MAX_BYTES: usize = 10 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const TIMEOUT_SECS: u64 = 20;
/// アプリ名・版を含めない一般的な文字列。
const USER_AGENT: &str = "Mozilla/5.0 (compatible)";

fn is_public_v4(a: Ipv4Addr) -> bool {
    let o = a.octets();
    !(a.is_loopback()
        || a.is_private()
        || a.is_link_local()
        || a.is_unspecified()
        || a.is_broadcast()
        || a.is_multicast()
        || a.is_documentation()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10（CGNAT）
        || o[0] >= 240) // 予約済み
}

/// 公開されたアドレスか。`false` のものへは接続しない。
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            // IPv4 を埋め込んだ形（::ffff:a.b.c.d と NAT64 64:ff9b::/96）は、IPv4 として調べる。
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let s = v6.segments();
            if s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
                let [a, b] = s[6].to_be_bytes();
                let [c, d] = s[7].to_be_bytes();
                return is_public_v4(Ipv4Addr::new(a, b, c, d));
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // fc00::/7（ユニークローカル）
                || (s[0] & 0xffc0) == 0xfe80 // fe80::/10（リンクローカル）
                || (s[0] == 0x2001 && s[1] == 0x0db8)) // ドキュメント用
        }
    }
}

/// 入力を URL にする。スキームが無ければ `https://` を補う。`http`/`https` 以外・認証情報つきは `BAD_URL`。
pub fn parse_url(input: &str) -> Result<Url, String> {
    let t = input.trim();
    if t.is_empty() || t.contains(char::is_whitespace) {
        return Err(BAD_URL.to_string());
    }
    let with_scheme = if t.contains("://") { t.to_string() } else { format!("https://{t}") };
    let url = Url::parse(&with_scheme).map_err(|_| BAD_URL.to_string())?;
    check_url(&url)?;
    Ok(url)
}

fn check_url(url: &Url) -> Result<(), String> {
    let ok = matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none();
    if ok { Ok(()) } else { Err(BAD_URL.to_string()) }
}

/// 全部の接続先が公開アドレスであること（1 つでも違えば断る）。
fn ensure_public(addrs: &[SocketAddr], allow_private: bool) -> Result<(), String> {
    if addrs.is_empty() {
        return Err("fetch-failed:no address".to_string());
    }
    if !allow_private && addrs.iter().any(|a| !is_public_ip(a.ip())) {
        return Err(BLOCKED.to_string());
    }
    Ok(())
}

async fn resolve(url: &Url, allow_private: bool) -> Result<Vec<SocketAddr>, String> {
    let port = url.port_or_known_default().ok_or_else(|| BAD_URL.to_string())?;
    let addrs: Vec<SocketAddr> = match url.host() {
        Some(Host::Ipv4(a)) => vec![SocketAddr::new(IpAddr::V4(a), port)],
        Some(Host::Ipv6(a)) => vec![SocketAddr::new(IpAddr::V6(a), port)],
        Some(Host::Domain(d)) => {
            let name = d.to_string();
            tauri::async_runtime::spawn_blocking(move || (name.as_str(), port).to_socket_addrs().map(|i| i.collect()))
                .await
                .map_err(|e| format!("fetch-failed:{e}"))?
                .map_err(|e| format!("fetch-failed:{e}"))?
        }
        None => return Err(BAD_URL.to_string()),
    };
    ensure_public(&addrs, allow_private)?;
    Ok(addrs)
}

/// 更新機能は暗号プロバイダを更新確認のときに初めて入れる。取得も自分で入れておく。
fn ensure_crypto() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // 「量子耐性が無い」という非推奨の警告。更新機能（tauri-plugin-updater）も同じ関数を使っている。
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

fn map_err(e: reqwest::Error) -> String {
    if e.is_timeout() { TIMEOUT.to_string() } else { format!("fetch-failed:{e}") }
}

struct Fetched {
    bytes: Vec<u8>,
    content_type: Option<String>,
    final_url: Url,
}

async fn fetch_bytes(input: &str, allow_private: bool) -> Result<Fetched, String> {
    ensure_crypto();
    let mut url = parse_url(input)?;
    let mut hops = 0usize;
    loop {
        let addrs = resolve(&url, allow_private).await?;
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(TIMEOUT_SECS))
            .user_agent(USER_AGENT);
        if let Some(Host::Domain(d)) = url.host() {
            builder = builder.resolve_to_addrs(d, &addrs);
        }
        let client = builder.build().map_err(|e| format!("fetch-failed:{e}"))?;
        let mut resp = client
            .get(url.clone())
            .header(reqwest::header::ACCEPT, "text/html,application/xhtml+xml;q=0.9,*/*;q=0.1")
            .send()
            .await
            .map_err(map_err)?;
        let status = resp.status();
        if status.is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
                .ok_or_else(|| format!("http-status:{}", status.as_u16()))?;
            hops += 1;
            if hops > MAX_REDIRECTS {
                return Err(TOO_MANY_REDIRECTS.to_string());
            }
            let next = url.join(&loc).map_err(|_| BAD_URL.to_string())?;
            check_url(&next)?;
            url = next;
            continue;
        }
        if !status.is_success() {
            return Err(format!("http-status:{}", status.as_u16()));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if let Some(ct) = &content_type {
            let l = ct.to_lowercase();
            if !(l.contains("text/html") || l.contains("application/xhtml")) {
                return Err(NOT_HTML.to_string());
            }
        }
        if resp.content_length().map_or(false, |n| n > MAX_BYTES as u64) {
            return Err(TOO_LARGE.to_string());
        }
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(map_err)? {
            if bytes.len() + chunk.len() > MAX_BYTES {
                return Err(TOO_LARGE.to_string());
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok(Fetched { bytes, content_type, final_url: url });
    }
}

struct Decoded {
    text: String,
    encoding: &'static str,
    /// ヘッダ・BOM・`<meta>` のどれかで宣言があったか。
    declared: bool,
    had_errors: bool,
}

/// `charset=` の値を取り出す（`text/html; charset="Shift_JIS"` や `<meta charset=utf-8>`）。
fn charset_after(s: &str) -> Option<&'static encoding_rs::Encoding> {
    let l = s.to_lowercase();
    let i = l.find("charset=")? + "charset=".len();
    let label: String = l[i..]
        .trim_start_matches(|c| c == '"' || c == '\'')
        .chars()
        .take_while(|c| !matches!(c, '"' | '\'' | ';' | '>' | ' ' | '/' | '\t' | '\r' | '\n'))
        .collect();
    encoding_rs::Encoding::for_label(label.as_bytes())
}

/// BOM → ヘッダの charset → 先頭 4 KB の `<meta>` の順に判定する。どれも無ければ UTF-8。
fn decode_html(bytes: &[u8], content_type: Option<&str>) -> Decoded {
    let (enc, declared) = if let Some((e, _)) = encoding_rs::Encoding::for_bom(bytes) {
        (e, true)
    } else if let Some(e) = content_type.and_then(charset_after) {
        (e, true)
    } else if let Some(e) = charset_after(&String::from_utf8_lossy(&bytes[..bytes.len().min(4096)])) {
        (e, true)
    } else {
        (encoding_rs::UTF_8, false)
    };
    let (text, used, had_errors) = enc.decode(bytes);
    Decoded { text: text.into_owned(), encoding: used.name(), declared, had_errors }
}

/// UNIX 秒から、UTC の `YYYY-MM-DD`。
fn utc_date(secs: u64) -> String {
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{:02}-{:02}", if m <= 2 { y + 1 } else { y }, m, d)
}

/// Markdown のリンク・画像の `](相対)` を、取得元を基準に絶対 URL にする。
/// コードブロック（```・~~~）の中は触らない。`#` だけのものと、すでに絶対のものはそのまま。
fn absolutize(md: &str, base: &Url) -> String {
    let mut out = String::with_capacity(md.len());
    let mut in_fence = false;
    for (n, line) in md.split('\n').enumerate() {
        if n > 0 {
            out.push('\n');
        }
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence {
            out.push_str(line);
            continue;
        }
        let mut rest = line;
        while let Some(i) = rest.find("](") {
            out.push_str(&rest[..i + 2]);
            rest = &rest[i + 2..];
            if rest.starts_with('<') {
                continue;
            }
            let end = rest.find(|c: char| c.is_whitespace() || c == ')').unwrap_or(rest.len());
            let dest = &rest[..end];
            let replaced = if dest.is_empty() || dest.starts_with('#') || Url::parse(dest).is_ok() {
                None
            } else {
                base.join(dest).ok()
            };
            match replaced {
                Some(u) => out.push_str(u.as_str()),
                None => out.push_str(dest),
            }
            rest = &rest[end..];
        }
        out.push_str(rest);
    }
    out
}

/// `<title>` の文字（実体参照は解く）。無い・空なら `None`。
fn page_title(html: &str) -> Option<String> {
    let lower = html.to_lowercase();
    let open = lower.find("<title")?;
    let start = open + lower[open..].find('>')? + 1;
    let end = start + lower[start..].find("</title")?;
    // 大文字小文字の変換で長さが変わる文字（İ など）があると、位置がずれる。範囲外・文字の途中なら諦める。
    let raw = html.get(start..end)?;
    // `<title>` は中にタグを持てない（文字と実体参照だけ）ので、段落に包んで変換すれば実体参照が解ける。
    let text = htmd::convert(&format!("<p>{raw}</p>")).ok()?;
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() { None } else { Some(text) }
}

/// `<th` / `<td` などのタグ名の直後が、タグ名の終わり（空白・`>`・`/`）か。`<thead` を `<th` と取り違えない。
fn tag_at(lower: &str, i: usize, name: &str) -> bool {
    lower[i..].starts_with(name)
        && lower[i + name.len()..].chars().next().map_or(false, |c| c.is_whitespace() || c == '>' || c == '/')
}

/// `from` 以降で、最初の `<name` / `</name`（開き・閉じ）の位置。
fn find_tag(lower: &str, from: usize, name: &str) -> Option<usize> {
    let pat = format!("<{name}");
    let mut at = from;
    while let Some(i) = lower[at..].find(&pat) {
        let pos = at + i;
        if tag_at(lower, pos, &pat) {
            return Some(pos);
        }
        at = pos + pat.len();
    }
    None
}

/// 見出し行（`<th>` か `<thead>`）の無い表は、`htmd` が表にせず、セルを段落に崩す（Excel・Numbers のコピーや、
/// 見出し行の無い Web の表は、ほとんどこの形）。**先頭の行のセルを `<th>` に昇格**してから渡す。
/// すでに見出しのある表・入れ子の表（外側も内側も）・閉じていない表には触らない。
fn promote_header_rows(html: &str) -> String {
    let lower = html.to_ascii_lowercase(); // 長さを変えない（位置が html と揃う）
    let mut out = String::with_capacity(html.len());
    let mut at = 0usize;
    while let Some(open) = find_tag(&lower, at, "table") {
        let Some(open_end) = lower[open..].find('>').map(|i| open + i + 1) else { break };
        // 対応する `</table>`（入れ子を数える）。
        let mut depth = 1usize;
        let mut scan = open_end;
        let mut close = None;
        while depth > 0 {
            let next_open = find_tag(&lower, scan, "table");
            let next_close = find_tag(&lower, scan, "/table");
            match (next_open, next_close) {
                (Some(o), Some(c)) if o < c => {
                    depth += 1;
                    scan = o + 6;
                }
                (_, Some(c)) => {
                    depth -= 1;
                    scan = c + 7;
                    if depth == 0 {
                        close = Some(c);
                    }
                }
                _ => break,
            }
        }
        let Some(close) = close else { break };
        out.push_str(&html[at..open_end]);
        let inner = &html[open_end..close];
        let inner_lower = &lower[open_end..close];
        let has_header = find_tag(inner_lower, 0, "th").is_some() || find_tag(inner_lower, 0, "thead").is_some();
        let nested = find_tag(inner_lower, 0, "table").is_some();
        if has_header || nested {
            out.push_str(inner);
        } else if let Some(tr) = find_tag(inner_lower, 0, "tr") {
            let tr_end = inner_lower[tr..].find("</tr").map_or(inner.len(), |i| tr + i);
            let (row, row_lower) = (&inner[tr..tr_end], &inner_lower[tr..tr_end]);
            out.push_str(&inner[..tr]);
            let mut p = 0usize;
            let mut cell = String::with_capacity(row.len());
            while p < row.len() {
                let rest = &row_lower[p..];
                if rest.starts_with("</td") && tag_at(row_lower, p, "</td") {
                    cell.push_str("</th");
                    p += 4;
                } else if rest.starts_with("<td") && tag_at(row_lower, p, "<td") {
                    cell.push_str("<th");
                    p += 3;
                } else {
                    let ch = row[p..].chars().next().unwrap();
                    cell.push(ch);
                    p += ch.len_utf8();
                }
            }
            out.push_str(&cell);
            out.push_str(&inner[tr_end..]);
        } else {
            out.push_str(inner);
        }
        at = close;
    }
    out.push_str(&html[at..]);
    out
}

fn converter() -> htmd::HtmlToMarkdown {
    htmd::HtmlToMarkdown::builder()
        // 箇条書きは `- 項目`、番号つきは `1. 項目`（MrMarkdown の他の出力・書き方に合わせる。既定は `*   項目`）。
        .options(htmd::options::Options {
            bullet_list_marker: htmd::options::BulletListMarker::Dash,
            ul_bullet_spacing: 1,
            ol_number_spacing: 1,
            ..Default::default()
        })
        .skip_tags(vec!["script", "style", "noscript", "template", "svg", "iframe", "head"])
        .build()
}

/// クリップボードの HTML（Web ページ・Word・Excel などからのコピー）を Markdown にする。通信しない。
/// ページ全体の取り込みと違い、`<title>` を見出しにせず、相対リンクも直さない（元の場所が分からない）。
/// 空なら `Err(NO_BODY)`、`MAX_BYTES` を超えれば `Err(TOO_LARGE)`。
pub fn fragment_to_markdown(html: &str) -> Result<String, String> {
    if html.len() > MAX_BYTES {
        return Err(TOO_LARGE.to_string());
    }
    let md = converter().convert(&promote_header_rows(html)).map_err(|e| format!("fetch-failed:{e}"))?;
    let md = md.trim().to_string();
    if md.is_empty() { Err(NO_BODY.to_string()) } else { Ok(md) }
}

/// HTML を Markdown にする（通信なし）。本文が空なら `Err(NO_BODY)`。
/// 本文に見出し（`# `）が 1 つも無く、`<title>` があるときは、それを先頭の見出しにする
/// （題名が `<title>` にしか無いページで、題名が消えないように）。
fn html_to_markdown(html: &str, base: &Url) -> Result<String, String> {
    let md = converter().convert(&promote_header_rows(html)).map_err(|e| format!("fetch-failed:{e}"))?;
    let md = absolutize(md.trim(), base);
    if md.trim().is_empty() {
        return Err(NO_BODY.to_string());
    }
    let has_heading = md.lines().any(|l| l.starts_with("# "));
    match page_title(html) {
        Some(title) if !has_heading => Ok(format!("# {title}\n\n{md}")),
        _ => Ok(md),
    }
}

fn page(fetched: &Fetched, start: &Url, secs: u64, lang: Lang) -> Result<String, String> {
    let dec = decode_html(&fetched.bytes, fetched.content_type.as_deref());
    let body = html_to_markdown(&dec.text, &fetched.final_url)?;
    let ja = lang == Lang::Ja;
    let date = utc_date(secs);
    let mut notes: Vec<String> = Vec::new();
    notes.push(if ja {
        format!("取得元: {}（{date} に取得）", start)
    } else {
        format!("Source: {} (fetched {date})", start)
    });
    if &fetched.final_url != start {
        notes.push(if ja {
            format!("転送先: {}", fetched.final_url)
        } else {
            format!("Redirected to: {}", fetched.final_url)
        });
    }
    if dec.encoding != "UTF-8" {
        notes.push(if ja {
            format!("{} として読みました", dec.encoding)
        } else {
            format!("Read as {}", dec.encoding)
        });
    }
    if dec.had_errors {
        notes.push(if ja {
            if dec.declared {
                "読み取れない文字があり、置き換えました".to_string()
            } else {
                "文字コードを判定できず、UTF-8 として読みました（読めない文字は置き換えました）".to_string()
            }
        } else if dec.declared {
            "Some characters could not be read and were replaced".to_string()
        } else {
            "The encoding could not be determined; read as UTF-8 (unreadable characters were replaced)".to_string()
        });
    }
    if body.contains("![") {
        notes.push(if ja {
            "画像は取得せず、URL のまま残しています".to_string()
        } else {
            "Images were not fetched; they stay as URLs".to_string()
        });
    }
    let mut out = callout(lang, &notes);
    out.push_str(&body);
    out.push('\n');
    Ok(out)
}

async fn fetch_with(input: &str, lang: Lang, allow_private: bool) -> Result<String, String> {
    let start = parse_url(input)?;
    let fetched = fetch_bytes(input, allow_private).await?;
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    page(&fetched, &start, secs, lang)
}

/// URL のページを取得して Markdown にする。公開アドレス以外へは接続しない。
pub async fn fetch(input: &str, lang: Lang) -> Result<String, String> {
    fetch_with(input, lang, false).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn only_public_addresses_are_public() {
        for ok in ["8.8.8.8", "1.1.1.1", "93.184.216.34", "2606:4700:4700::1111"] {
            assert!(is_public_ip(ip(ok)), "{ok}");
        }
        for ng in [
            "127.0.0.1", "127.8.8.8", "10.0.0.1", "172.16.0.1", "172.31.255.255", "192.168.1.1", "169.254.169.254",
            "0.0.0.0", "100.64.0.1", "100.127.255.255", "224.0.0.1", "255.255.255.255", "240.0.0.1", "192.0.2.1",
            "::1", "::", "fe80::1", "fc00::1", "fd12:3456::1", "ff02::1", "2001:db8::1",
            "::ffff:127.0.0.1", "::ffff:10.0.0.1", "::ffff:169.254.169.254", "64:ff9b::7f00:1", "64:ff9b::a00:1",
        ] {
            assert!(!is_public_ip(ip(ng)), "{ng}");
        }
        // 境目: 100.63 と 172.32 は公開。
        assert!(is_public_ip(ip("100.63.255.255")));
        assert!(is_public_ip(ip("172.32.0.1")));
        assert!(is_public_ip(ip("::ffff:8.8.8.8")));
    }

    #[test]
    fn urls_are_parsed_and_unsafe_ones_refused() {
        assert_eq!(parse_url("https://example.com/a?b=1#c").unwrap().as_str(), "https://example.com/a?b=1#c");
        assert_eq!(parse_url("  example.com/path ").unwrap().as_str(), "https://example.com/path");
        assert_eq!(parse_url("http://example.com").unwrap().scheme(), "http");
        for bad in [
            "", "   ", "file:///etc/passwd", "ftp://example.com", "javascript:alert(1)", "data:text/html,hi",
            "https://user:pw@example.com/", "https://user@example.com/", "https://", "a b", "http://exa mple.com",
        ] {
            assert_eq!(parse_url(bad).unwrap_err(), BAD_URL, "{bad:?}");
        }
    }

    #[test]
    fn resolved_addresses_must_all_be_public() {
        let pub1: SocketAddr = "8.8.8.8:443".parse().unwrap();
        let loop1: SocketAddr = "127.0.0.1:443".parse().unwrap();
        assert!(ensure_public(&[pub1], false).is_ok());
        assert_eq!(ensure_public(&[loop1], false).unwrap_err(), BLOCKED);
        // 1 つでも公開でなければ断る（DNS が公開と私設を混ぜて返す場合）。
        assert_eq!(ensure_public(&[pub1, loop1], false).unwrap_err(), BLOCKED);
        assert!(ensure_public(&[loop1], true).is_ok());
        assert!(ensure_public(&[], false).is_err());
    }

    #[test]
    fn utc_dates_are_right() {
        assert_eq!(utc_date(0), "1970-01-01");
        assert_eq!(utc_date(951_782_400), "2000-02-29"); // うるう日
        assert_eq!(utc_date(1_765_195_200), "2025-12-08");
        assert_eq!(utc_date(4_102_444_799), "2099-12-31");
    }

    #[test]
    fn charset_is_read_from_bom_header_then_meta_and_defaults_to_utf8() {
        let sjis = encoding_rs::SHIFT_JIS.encode("<p>日本語の本文</p>").0.into_owned();
        // ヘッダ
        let d = decode_html(&sjis, Some("text/html; charset=Shift_JIS"));
        assert!(d.text.contains("日本語の本文") && d.declared && !d.had_errors, "{}", d.text);
        // meta（ヘッダに無いとき）
        let mut with_meta = b"<html><head><meta charset=\"shift_jis\"></head>".to_vec();
        with_meta.extend_from_slice(&encoding_rs::SHIFT_JIS.encode("<p>こんにちは</p>").0);
        let d = decode_html(&with_meta, Some("text/html"));
        assert!(d.text.contains("こんにちは") && d.declared, "{}", d.text);
        // `<meta http-equiv=... content="text/html; charset=euc-jp">` の形
        let mut equiv = b"<meta http-equiv=\"Content-Type\" content=\"text/html; charset=euc-jp\">".to_vec();
        equiv.extend_from_slice(&encoding_rs::EUC_JP.encode("<p>漢字</p>").0);
        assert!(decode_html(&equiv, None).text.contains("漢字"));
        // BOM はヘッダより先
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice("<p>あ</p>".as_bytes());
        let d = decode_html(&bom, Some("text/html; charset=shift_jis"));
        assert!(d.text.contains('あ') && d.encoding == "UTF-8", "{}", d.text);
        // 宣言が無く UTF-8 でもない → 置き換えて、宣言なしとして知らせる
        let d = decode_html(&[b'<', b'p', b'>', 0xFF, 0xFE, b'x'], None);
        assert!(d.had_errors && !d.declared);
        // 宣言なしの UTF-8
        let d = decode_html("<p>あ</p>".as_bytes(), None);
        assert!(!d.had_errors && !d.declared && d.text.contains('あ'));
    }

    fn base() -> Url {
        Url::parse("https://example.com/dir/page.html").unwrap()
    }

    #[test]
    fn html_becomes_markdown_without_scripts_styles_or_the_head() {
        let html = "<html><head><title>タイトル</title><style>p{color:red}</style></head><body>\
            <script>alert(1)</script><h1>見出し</h1><p>本文 <b>太字</b> と <a href=\"/a\">リンク</a></p>\
            <ul><li>一</li><li>二</li></ul><noscript>JS を有効に</noscript></body></html>";
        let md = html_to_markdown(html, &base()).unwrap();
        assert!(md.contains("# 見出し"), "{md}");
        // 本文に見出しがあるので、`<title>` は重ねて出さない。
        assert_eq!(md.matches("\n# ").count() + usize::from(md.starts_with("# ")), 1, "{md}");
        assert!(md.contains("**太字**"), "{md}");
        assert!(md.contains("[リンク](https://example.com/a)"), "{md}");
        assert!(md.contains("- 一") && md.contains("- 二"), "{md}");
        for gone in ["alert", "color:red", "JS を有効に", "タイトル"] {
            assert!(!md.contains(gone), "{gone}: {md}");
        }
    }

    #[test]
    fn a_page_whose_only_heading_is_the_title_keeps_it() {
        let html = "<html><head><title>Example &amp; Domain</title></head><body><p>本文</p></body></html>";
        let md = html_to_markdown(html, &base()).unwrap();
        // 実体参照は解け、Markdown の特殊文字（`&` など）は htmd がエスケープする（表示では `&` に戻る）。
        assert!(md.starts_with("# Example \\& Domain\n\n本文"), "{md}");
        // 題名に Markdown の記号があっても、見出しを壊さない。
        let md = html_to_markdown("<title>*強調* と # 記号</title><p>本文</p>", &base()).unwrap();
        assert!(md.starts_with("# \\*強調\\* と # 記号\n\n"), "{md}");
        // `<title>` が無い・空なら、何も足さない。
        assert_eq!(html_to_markdown("<body><p>本文</p></body>", &base()).unwrap(), "本文");
        assert_eq!(html_to_markdown("<head><title> </title></head><body><p>本文</p></body>", &base()).unwrap(), "本文");
        // 大文字の `<TITLE>`、改行・空白の入った題名。
        let md = html_to_markdown("<HEAD><TITLE>\n  二行\n  の題名 </TITLE></HEAD><BODY><P>本文</P></BODY>", &base()).unwrap();
        assert!(md.starts_with("# 二行 の題名\n\n"), "{md}");
    }

    #[test]
    fn clipboard_html_becomes_markdown_without_a_title_heading_or_rewritten_links() {
        // ブラウザがクリップボードに入れる形（meta と、断片の目印のコメント）。
        let html = "<meta charset='utf-8'><html><body><!--StartFragment--><h2>見出し</h2><p>文 <a href=\"/rel\">リンク</a> と<em>強調</em></p>\
            <ul><li>一</li><li>二</li></ul><!--EndFragment--></body></html>";
        let md = fragment_to_markdown(html).unwrap();
        assert!(md.starts_with("## 見出し"), "{md}");
        assert!(md.contains("[リンク](/rel)"), "相対リンクは元の場所が分からないので、そのまま: {md}");
        assert!(md.contains("*強調*") && md.contains("- 一"), "{md}");
        assert!(!md.contains("StartFragment"), "{md}");
        // `<title>` だけのコピーは、見出しにしない（取り込みとは違う）。
        assert_eq!(fragment_to_markdown("<title>題名</title><p>本文</p>").unwrap(), "本文");
        // 空・大きすぎ
        assert_eq!(fragment_to_markdown("<div> </div>").unwrap_err(), NO_BODY);
        assert_eq!(fragment_to_markdown(&" ".repeat(MAX_BYTES + 1)).unwrap_err(), TOO_LARGE);
    }

    #[test]
    fn a_copied_excel_table_becomes_a_markdown_table() {
        // Excel のコピーが入れる HTML の形（名前空間・style・colgroup つき）。
        let html = "<html xmlns:o=\"urn:schemas-microsoft-com:office:office\"><head><style>td{mso-number-format:General}</style></head><body>\
            <table border=0 cellpadding=0 cellspacing=0 width=128><col width=64 span=2><tr><td>名前</td><td>金額</td></tr>\
            <tr><td>田中</td><td align=right>1000</td></tr></table></body></html>";
        let md = fragment_to_markdown(html).unwrap();
        assert!(md.contains("| 名前") && md.contains("| 田中") && md.contains("1000"), "{md}");
        assert!(!md.contains("mso-number-format"), "{md}");
    }

    #[test]
    fn a_table_without_a_header_row_gets_its_first_row_promoted() {
        let html = "<TABLE class=x><TR><TD>名前</TD><td colspan=1>金額</td></TR><tr><td>田中</td><td>1000</td></tr></TABLE>";
        let out = promote_header_rows(html);
        assert!(out.contains("<TH>名前") || out.to_lowercase().contains("<th>名前"), "{out}");
        assert_eq!(out.to_lowercase().matches("<th").count(), 2, "{out}");
        assert!(out.contains("田中") && out.to_lowercase().contains("<td>田中"), "2 行目以降は td のまま: {out}");
        let md = fragment_to_markdown(html).unwrap();
        assert!(md.contains("| 名前") && md.contains("| 金額") && md.contains("| 田中"), "{md}");
        assert!(md.lines().any(|l| l.starts_with("| ---") || l.starts_with("|---") || l.contains("---")), "{md}");
    }

    #[test]
    fn tables_that_already_have_headers_or_are_nested_are_left_alone() {
        let with_th = "<table><tr><th>見出し</th></tr><tr><td>本体</td></tr></table>";
        assert_eq!(promote_header_rows(with_th), with_th);
        let with_thead = "<table><thead><tr><td>見出し</td></tr></thead><tbody><tr><td>本体</td></tr></tbody></table>";
        assert_eq!(promote_header_rows(with_thead), with_thead);
        let nested = "<table><tr><td><table><tr><td>内</td></tr></table></td></tr></table>";
        assert_eq!(promote_header_rows(nested), nested);
        // 閉じていない表・表の無い HTML・日本語の本文は、そのまま。
        assert_eq!(promote_header_rows("<table><tr><td>あ"), "<table><tr><td>あ");
        assert_eq!(promote_header_rows("<p>本文 <b>強調</b></p>"), "<p>本文 <b>強調</b></p>");
        // 表のあとの本文も、表が 2 つあっても、落ちない。
        let two = "<p>前</p><table><tr><td>A</td></tr></table><p>中</p><table><tr><td>B</td></tr></table><p>後</p>";
        let out = promote_header_rows(two);
        assert!(out.starts_with("<p>前</p>") && out.ends_with("<p>後</p>") && out.contains("<p>中</p>"), "{out}");
        assert_eq!(out.matches("<th>").count(), 2, "{out}");
    }

    #[test]
    fn a_page_table_without_th_is_a_table_in_the_fetched_page_too() {
        let html = "<html><body><h1>給与</h1><table><tr><td>選手</td><td>年俸</td></tr><tr><td>A</td><td>10</td></tr></table></body></html>";
        let md = html_to_markdown(html, &base()).unwrap();
        assert!(md.contains("| 選手") && md.contains("| A"), "{md}");
    }

    #[test]
    fn tables_and_code_survive() {
        let html = "<table><thead><tr><th>言語</th><th>年</th></tr></thead><tbody><tr><td>Rust</td><td>2010</td></tr></tbody></table>\
            <pre><code>let x = 1;\n</code></pre>";
        let md = html_to_markdown(html, &base()).unwrap();
        assert!(md.contains("| 言語") && md.contains("| Rust"), "{md}");
        assert!(md.contains("let x = 1;"), "{md}");
    }

    #[test]
    fn relative_links_and_images_are_made_absolute_but_not_inside_code() {
        let md = "[a](../up) ![i](img/p.png \"t\") [h](#top) [x](https://other.example/z) [m](mailto:a@b.c)\n\
            ```\n[in code](rel/path)\n```\n[after](q?x=1)";
        let out = absolutize(md, &base());
        assert!(out.contains("[a](https://example.com/up)"), "{out}");
        assert!(out.contains("![i](https://example.com/dir/img/p.png \"t\")"), "{out}");
        assert!(out.contains("[h](#top)"), "{out}");
        assert!(out.contains("[x](https://other.example/z)") && out.contains("[m](mailto:a@b.c)"), "{out}");
        assert!(out.contains("[in code](rel/path)"), "{out}");
        assert!(out.contains("[after](https://example.com/dir/q?x=1)"), "{out}");
        // 協定相対（//cdn…）も、取得元のスキームで絶対にする。
        assert!(absolutize("[c](//cdn.example/x.js)", &base()).contains("(https://cdn.example/x.js)"));
    }

    #[test]
    fn an_empty_body_is_reported_not_shown_as_a_blank_document() {
        let spa = "<html><head><title>app</title></head><body><div id=\"root\"></div><script>render()</script></body></html>";
        assert_eq!(html_to_markdown(spa, &base()).unwrap_err(), NO_BODY);
        assert_eq!(html_to_markdown("", &base()).unwrap_err(), NO_BODY);
    }

    fn fetched(html: &str, final_url: &str) -> Fetched {
        Fetched {
            bytes: html.as_bytes().to_vec(),
            content_type: Some("text/html; charset=utf-8".into()),
            final_url: Url::parse(final_url).unwrap(),
        }
    }

    #[test]
    fn the_page_starts_with_a_note_naming_the_source_the_date_and_what_was_left_out() {
        let f = fetched("<p>本文</p><img src=\"/p.png\" alt=\"図\">", "https://example.com/final");
        let start = Url::parse("https://example.com/start").unwrap();
        let md = page(&f, &start, 1_765_195_200, Lang::Ja).unwrap();
        assert!(md.starts_with("> [!NOTE]\n"), "{md}");
        assert!(md.contains("取得元: https://example.com/start（2025-12-08 に取得）"), "{md}");
        assert!(md.contains("転送先: https://example.com/final"), "{md}");
        assert!(md.contains("画像は取得せず、URL のまま残しています"), "{md}");
        assert!(md.contains("![図](https://example.com/p.png)"), "{md}");
        let en = page(&f, &start, 1_765_195_200, Lang::En).unwrap();
        assert!(en.contains("Source: https://example.com/start (fetched 2025-12-08)"), "{en}");
        assert!(en.contains("Images were not fetched"), "{en}");
        // 転送が無く、画像も無ければ、取得元の 1 行だけ。
        let plain = fetched("<p>本文</p>", "https://example.com/start");
        let md = page(&plain, &start, 0, Lang::Ja).unwrap();
        assert!(!md.contains("転送先") && !md.contains("画像は"), "{md}");
    }

    #[test]
    fn a_non_utf8_page_says_how_it_was_read() {
        let f = Fetched {
            bytes: encoding_rs::SHIFT_JIS.encode("<p>日本語</p>").0.into_owned(),
            content_type: Some("text/html; charset=Shift_JIS".into()),
            final_url: Url::parse("https://example.com/").unwrap(),
        };
        let md = page(&f, &f.final_url.clone(), 0, Lang::Ja).unwrap();
        assert!(md.contains("Shift_JIS として読みました") && md.contains("日本語"), "{md}");
    }

    // ---- 手元の小さなサーバーに対する取得（外へは出ない）。`allow_private` はこの試験だけで true。

    fn http(status: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
        let mut r = format!("HTTP/1.1 {status}\r\nConnection: close\r\n").into_bytes();
        for h in headers {
            r.extend_from_slice(h.as_bytes());
            r.extend_from_slice(b"\r\n");
        }
        r.extend_from_slice(b"\r\n");
        r.extend_from_slice(body);
        r
    }

    /// 来た順に、用意した応答を 1 つずつ返す。ポートを返す。
    fn serve(responses: Vec<Vec<u8>>) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for resp in responses {
                let Ok((mut s, _)) = l.accept() else { return };
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(&resp);
            }
        });
        port
    }

    fn run(url: &str, allow_private: bool) -> Result<String, String> {
        tauri::async_runtime::block_on(fetch_with(url, Lang::Ja, allow_private))
    }

    #[test]
    fn a_page_is_fetched_and_converted() {
        let body = "<html><body><h1>こんにちは</h1><p>本文</p></body></html>";
        let port = serve(vec![http(
            "200 OK",
            &["Content-Type: text/html; charset=utf-8", &format!("Content-Length: {}", body.len())],
            body.as_bytes(),
        )]);
        let md = run(&format!("http://127.0.0.1:{port}/x"), true).unwrap();
        assert!(md.contains("# こんにちは") && md.contains("本文"), "{md}");
        assert!(md.contains(&format!("取得元: http://127.0.0.1:{port}/x")), "{md}");
    }

    #[test]
    fn local_and_private_addresses_are_refused_before_connecting() {
        // 製品の入り口（allow_private = false）。サーバーを立てても、接続しないまま断る。
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        l.set_nonblocking(true).unwrap();
        for u in [
            format!("http://127.0.0.1:{port}/"),
            format!("http://localhost:{port}/"),
            format!("http://[::1]:{port}/"),
            format!("http://0.0.0.0:{port}/"),
            "http://169.254.169.254/latest/meta-data/".to_string(),
            "http://10.0.0.1/".to_string(),
            "http://192.168.0.1/".to_string(),
            "http://2130706433/".to_string(), // 127.0.0.1 の 10 進表記
            "http://0x7f.1/".to_string(),     // 16 進・省略表記
        ] {
            assert_eq!(run(&u, false).unwrap_err(), BLOCKED, "{u}");
        }
        assert!(l.accept().is_err(), "断るべき宛先へ接続してしまった");
        // スキームも断る
        assert_eq!(run("file:///etc/hosts", false).unwrap_err(), BAD_URL);
    }

    #[test]
    fn redirects_are_followed_and_reported() {
        let body = "<p>着いた</p>";
        let ok = http("200 OK", &["Content-Type: text/html", &format!("Content-Length: {}", body.len())], body.as_bytes());
        let port = serve(vec![http("302 Found", &["Location: /b", "Content-Length: 0"], b""), ok]);
        let md = run(&format!("http://127.0.0.1:{port}/a"), true).unwrap();
        assert!(md.contains("着いた") && md.contains(&format!("転送先: http://127.0.0.1:{port}/b")), "{md}");
    }

    #[test]
    fn a_redirect_loop_stops() {
        let hop = || http("302 Found", &["Location: /again", "Content-Length: 0"], b"");
        let port = serve((0..10).map(|_| hop()).collect());
        assert_eq!(run(&format!("http://127.0.0.1:{port}/"), true).unwrap_err(), TOO_MANY_REDIRECTS);
    }

    #[test]
    fn a_redirect_to_another_scheme_or_with_credentials_is_refused() {
        for loc in ["file:///etc/passwd", "ftp://example.com/", "http://u:p@example.com/"] {
            let port = serve(vec![http("302 Found", &[&format!("Location: {loc}"), "Content-Length: 0"], b"")]);
            assert_eq!(run(&format!("http://127.0.0.1:{port}/"), true).unwrap_err(), BAD_URL, "{loc}");
        }
    }

    #[test]
    fn errors_say_why() {
        let port = serve(vec![http("404 Not Found", &["Content-Length: 0"], b"")]);
        assert_eq!(run(&format!("http://127.0.0.1:{port}/"), true).unwrap_err(), "http-status:404");
        let port = serve(vec![http("200 OK", &["Content-Type: application/pdf", "Content-Length: 4"], b"%PDF")]);
        assert_eq!(run(&format!("http://127.0.0.1:{port}/"), true).unwrap_err(), NOT_HTML);
        let spa: &[u8] = b"<div id=\"root\"></div><script>x</script>";
        let port = serve(vec![http("200 OK", &["Content-Type: text/html", &format!("Content-Length: {}", spa.len())], spa)]);
        assert_eq!(run(&format!("http://127.0.0.1:{port}/"), true).unwrap_err(), NO_BODY);
    }

    /// 本物の HTTPS（暗号プロバイダ・証明書の検証・名前の固定）の確認。外へ出るので、通常は走らせない:
    /// `cargo test --offline https_ -- --ignored`
    #[test]
    #[ignore]
    fn https_a_real_public_page_is_fetched() {
        let md = run("https://example.com/", false).unwrap();
        assert!(md.contains("# Example Domain"), "{md}"); // 題名は `<title>` にしか無いページ
        assert!(md.contains("取得元: https://example.com/"), "{md}");
        // 証明書が合わない宛先は、取得に失敗する（黙って通さない）。
        let err = run("https://self-signed.badssl.com/", false).unwrap_err();
        assert!(err.starts_with("fetch-failed:"), "{err}");
    }

    #[test]
    fn a_body_over_the_cap_is_refused_whether_or_not_the_length_is_declared() {
        let big = vec![b'a'; MAX_BYTES + 10];
        // 長さを宣言している → 読む前に断る
        let port = serve(vec![http("200 OK", &["Content-Type: text/html", &format!("Content-Length: {}", big.len())], &big)]);
        assert_eq!(run(&format!("http://127.0.0.1:{port}/"), true).unwrap_err(), TOO_LARGE);
        // 長さを宣言しない（接続を閉じるまで続く）→ 読みながら止める
        let port = serve(vec![http("200 OK", &["Content-Type: text/html"], &big)]);
        assert_eq!(run(&format!("http://127.0.0.1:{port}/"), true).unwrap_err(), TOO_LARGE);
    }
}
