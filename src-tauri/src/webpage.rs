//! Web ページ（URL）を取得して Markdown にする。設計書: `~/Git/Dock/spec/MrMarkdown/url-import/design.md`。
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

/// `<td>` ⇄ `<th>` のタグ名を付け替える（大文字小文字は問わない。`<thead>` などは触らない）。
fn retag_cells(row: &str, from: &str, to: &str) -> String {
    let lower = row.to_ascii_lowercase();
    let (open_from, close_from) = (format!("<{from}"), format!("</{from}"));
    let mut out = String::with_capacity(row.len());
    let mut p = 0usize;
    while p < row.len() {
        if lower[p..].starts_with(&close_from) && tag_at(&lower, p, &close_from) {
            out.push_str(&format!("</{to}"));
            p += close_from.len();
        } else if lower[p..].starts_with(&open_from) && tag_at(&lower, p, &open_from) {
            out.push_str(&format!("<{to}"));
            p += open_from.len();
        } else {
            let ch = row[p..].chars().next().unwrap();
            out.push(ch);
            p += ch.len_utf8();
        }
    }
    out
}

/// `<tr …>…</tr>` を、`inner` の中から順に（開始位置, 終了位置（`</tr>` の直前））で返す。
fn row_spans(lower: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut at = 0usize;
    while let Some(start) = find_tag(lower, at, "tr") {
        let end = lower[start..].find("</tr").map_or(lower.len(), |i| start + i);
        spans.push((start, end));
        at = end.max(start + 3);
    }
    spans
}

/// 入れ子でない `<table>` ごとに、中身（`<table …>` と `</table>` の間）を `f` で書き換える。
/// `f` が `None` を返せば、そのまま。入れ子の表（外側も内側も）・閉じていない表には触らない。
fn rewrite_tables(html: &str, f: impl Fn(&str, &str) -> Option<String>) -> String {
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
        let (inner, inner_lower) = (&html[open_end..close], &lower[open_end..close]);
        let nested = find_tag(inner_lower, 0, "table").is_some();
        match if nested { None } else { f(inner, inner_lower) } {
            Some(new_inner) => out.push_str(&new_inner),
            None => out.push_str(inner),
        }
        at = close;
    }
    out.push_str(&html[at..]);
    out
}

/// タグ（小文字にしたもの）の `colspan` の値。無い・読めない・1 以下は 1。上限 100（巨大な値で表が膨らまないように）。
fn colspan_of(tag_lower: &str) -> usize {
    let Some(i) = tag_lower.find("colspan") else { return 1 };
    let digits: String = tag_lower[i + 7..]
        .trim_start_matches(|c: char| c.is_whitespace() || c == '=' || c == '"' || c == '\'')
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<usize>().unwrap_or(1).clamp(1, 100)
}

/// `colspan="N"` のセルの後ろに、空のセルを N-1 個足す。`htmd` は `colspan` を無視するので、そのままだと、
/// またがる見出し（`EST. SALARY` が 2 列にまたがる、など）が、下の列とずれた位置に入る。
/// Markdown の表に「またがる」は無いので、見た目は、空のセルが並ぶ形になる（`rowspan` は未対応）。
fn expand_colspans(html: &str) -> String {
    rewrite_tables(html, |inner, lower| {
        let mut out = String::with_capacity(inner.len());
        let mut p = 0usize;
        let mut changed = false;
        loop {
            let next = [find_tag(lower, p, "td").map(|i| (i, "td")), find_tag(lower, p, "th").map(|i| (i, "th"))]
                .into_iter()
                .flatten()
                .min_by_key(|x| x.0);
            let Some((i, kind)) = next else { break };
            let Some(tag_end) = lower[i..].find('>').map(|j| i + j + 1) else { break };
            let n = colspan_of(&lower[i..tag_end]);
            let close_pat = format!("</{kind}");
            let Some(c) = lower[tag_end..].find(&close_pat).map(|j| tag_end + j) else { break };
            let Some(c_end) = lower[c..].find('>').map(|j| c + j + 1) else { break };
            out.push_str(&inner[p..c_end]);
            for _ in 1..n {
                out.push_str(&format!("<{kind}></{kind}>"));
                changed = true;
            }
            p = c_end;
        }
        if !changed {
            return None;
        }
        out.push_str(&inner[p..]);
        Some(out)
    })
}

/// 表の見出しを、`htmd` が表にできる形に整える（できない形だと、表にならず、セルが段落に崩れる）。
/// - **見出し行（`<th>` か `<thead>`）の無い表**（Excel・Numbers のコピーや、多くの Web の表）:
///   先頭の行のセルを `<th>` に昇格する。
/// - **`<thead>` に行が複数ある表**（上にグループ名、下に列名、など）: `htmd` は最初の行だけを見出しにし、
///   下の列名を落としてしまう。**いちばん下の行を見出しにし、上の行は本文の先頭の行にする**（何も落とさない）。
/// すでに普通の見出しのある表・入れ子の表・閉じていない表には触らない。
fn promote_header_rows(html: &str) -> String {
    promote_header_rows_counted(html).0
}

/// `promote_header_rows` と、「見出しの段を入れ替えた表」の数。
fn promote_header_rows_counted(html: &str) -> (String, usize) {
    let merged = std::cell::Cell::new(0usize);
    let expanded = expand_colspans(html);
    let out = rewrite_tables(&expanded, |inner, lower| {
        let thead_open = find_tag(lower, 0, "thead");
        if let Some(t_open) = thead_open {
            let t_close = lower[t_open..].find("</thead").map(|i| t_open + i)?;
            let head_lower = &lower[t_open..t_close];
            let rows = row_spans(head_lower);
            if rows.len() < 2 {
                return None;
            }
            // 最後の行を残し、それより上の行を td にして、本文の先頭へ移す。
            let moved: String = rows[..rows.len() - 1]
                .iter()
                .map(|&(a, b)| format!("{}</tr>", retag_cells(&inner[t_open + a..t_open + b], "th", "td")))
                .collect();
            let last_start = t_open + rows[rows.len() - 1].0;
            let head_first = t_open + rows[0].0;
            let t_close_end = lower[t_close..].find('>').map_or(t_close, |i| t_close + i + 1);
            // thead の中身を「最後の行だけ」にする。
            let new_head = format!("{}{}", &inner[t_open..head_first], &inner[last_start..t_close_end]);
            let after = &inner[t_close_end..];
            let after_lower = &lower[t_close_end..];
            // 本文の先頭: `<tbody …>` の直後。無ければ、`</thead>` の直後に、行をそのまま置く。
            let body_insert = find_tag(after_lower, 0, "tbody")
                .and_then(|i| after_lower[i..].find('>').map(|j| i + j + 1))
                .unwrap_or(0);
            let mut out = String::with_capacity(inner.len() + moved.len());
            out.push_str(&inner[..t_open]);
            out.push_str(&new_head);
            out.push_str(&after[..body_insert]);
            out.push_str(&moved);
            out.push_str(&after[body_insert..]);
            merged.set(merged.get() + 1);
            return Some(out);
        }
        if find_tag(lower, 0, "th").is_some() {
            return None;
        }
        let rows = row_spans(lower);
        let &(a, b) = rows.first()?;
        Some(format!("{}{}{}", &inner[..a], retag_cells(&inner[a..b], "td", "th"), &inner[b..]))
    });
    (out, merged.get())
}

/// 数字だけ（通貨記号・桁区切り・小数点・%・先頭の符号・括弧）のセルか。日付（`Dec 5, 2026`）・文字・
/// 途中に `-` のあるもの（`2026-12-08`・電話番号）は違う。
fn is_numeric_cell(c: &str) -> bool {
    let t = c.trim();
    let body = t.strip_prefix(['-', '\u{2212}', '+']).unwrap_or(t);
    body.chars().any(|ch| ch.is_ascii_digit())
        && body.chars().all(|ch| ch.is_ascii_digit() || matches!(ch, ',' | '.' | '%' | '(' | ')' | ' ' | '£' | '$' | '€' | '¥' | '\u{ffe5}'))
}

/// 表の行の、桁そろえの空白を詰める。`htmd` は、いちばん長いセルに合わせて全行を空白で埋めるので、
/// 説明文の長いセルが 1 つあるだけで、行が数千文字になり、編集できなくなる。区切り行は `---` に揃える。
/// **数字のセルが 8 割以上を占める列は、右そろえ（`---:`）にする**（金額などの桁が読みやすい）。
/// 行頭の字下げ（リストの中の表）は残す。コードブロックの中は触らない。
fn compact_tables(md: &str) -> String {
    fn cells(line: &str) -> Vec<String> {
        let t = line.trim();
        let t = t.strip_prefix('|').unwrap_or(t);
        let t = t.strip_suffix('|').filter(|_| !t.ends_with("\\|")).unwrap_or(t);
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut prev_backslash = false;
        for c in t.chars() {
            if c == '|' && !prev_backslash {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.push(c);
            }
            prev_backslash = c == '\\' && !prev_backslash;
        }
        out.push(cur);
        out
    }
    fn is_sep(cs: &[String]) -> bool {
        cs.iter().all(|c| {
            let c = c.trim();
            !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':')
        })
    }
    /// 連続した表の行（同じ字下げ）を書き直す。
    fn flush(block: &mut Vec<String>, out: &mut Vec<String>) {
        if block.is_empty() {
            return;
        }
        let parsed: Vec<(String, Vec<String>)> = block
            .iter()
            .map(|l| {
                let t = l.trim_start();
                (l[..l.len() - t.len()].to_string(), cells(l))
            })
            .collect();
        let sep_at = parsed.iter().position(|(_, c)| is_sep(c));
        let width = parsed.iter().map(|(_, c)| c.len()).max().unwrap_or(0);
        // 数字の列（区切り行より下の、空でないセルの 8 割以上が数字。2 個以上）。
        let mut right = vec![false; width];
        if let Some(sep) = sep_at {
            for (col, flag) in right.iter_mut().enumerate() {
                let vals: Vec<&str> = parsed[sep + 1..]
                    .iter()
                    .filter_map(|(_, c)| c.get(col).map(|v| v.trim()))
                    .filter(|v| !v.is_empty())
                    .collect();
                let numeric = vals.iter().filter(|v| is_numeric_cell(v)).count();
                *flag = numeric >= 2 && numeric * 10 >= vals.len() * 8;
            }
        }
        for (i, (indent, cs)) in parsed.iter().enumerate() {
            let mut line = format!("{indent}|");
            for (col, c) in cs.iter().enumerate() {
                let c = c.trim();
                if Some(i) == sep_at {
                    let left = c.starts_with(':');
                    let rt = c.ends_with(':') || right.get(col).copied().unwrap_or(false);
                    line.push_str(&format!(" {}---{} |", if left { ":" } else { "" }, if rt { ":" } else { "" }));
                } else {
                    line.push(' ');
                    line.push_str(&c.split_whitespace().collect::<Vec<_>>().join(" "));
                    line.push_str(" |");
                }
            }
            out.push(line);
        }
        block.clear();
    }
    let mut in_fence = false;
    let mut lines_out: Vec<String> = Vec::new();
    let mut block: Vec<String> = Vec::new();
    for line in md.split('\n') {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            flush(&mut block, &mut lines_out);
            in_fence = !in_fence;
            lines_out.push(line.to_string());
            continue;
        }
        let indent = line.len() - t.len();
        let is_row = !in_fence && t.starts_with('|') && t.trim_end().ends_with('|');
        // 字下げが変わったら、別の表。
        if is_row && block.first().map_or(false, |b| b.len() - b.trim_start().len() != indent) {
            flush(&mut block, &mut lines_out);
        }
        if is_row {
            block.push(line.to_string());
        } else {
            flush(&mut block, &mut lines_out);
            lines_out.push(line.to_string());
        }
    }
    flush(&mut block, &mut lines_out);
    lines_out.join("\n")
}

/// `<main>` の中身（入れ子は数える）。無ければ `None`。サイト全体のメニュー・フッターを除いて、本文だけを取るため。
const VOID_TAGS: [&str; 14] = ["area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr"];

/// 開始タグ（`<` から `>` まで。小文字にしたもの）が、画面には出ない要素を示すか。CSS は読まず、
/// 属性と、広く使われる枠組み（Bootstrap）の決まったクラス名だけで見る。
/// `hidden`・`aria-hidden="true"`・`display:none`・`modal`・`dropdown-menu`・`d-none`・`collapse`（`show` が無いもの）・
/// `visually-hidden`・`sr-only`。画面幅で出る `d-md-block` などが付いた `d-none` は、出る場合があるので残す。
fn is_hidden_tag(tag: &str) -> bool {
    let attr_bool = |name: &str| {
        tag.match_indices(name).any(|(i, _)| {
            let before = tag[..i].chars().last();
            let after = tag[i + name.len()..].chars().next();
            matches!(before, Some(c) if c.is_whitespace() || c == '"' || c == '\'')
                && matches!(after, Some(c) if c.is_whitespace() || c == '>' || c == '=' || c == '/')
        })
    };
    if attr_bool("hidden") && !tag.contains("type=\"hidden\"") && !tag.contains("type=hidden") {
        return true;
    }
    if tag.contains("aria-hidden=\"true\"") || tag.contains("aria-hidden='true'") || tag.contains("aria-hidden=true") {
        return true;
    }
    let squeezed: String = tag.chars().filter(|c| !c.is_whitespace()).collect();
    if squeezed.contains("display:none") {
        return true;
    }
    let Some(ci) = tag.find("class=") else { return false };
    let rest = &tag[ci + 6..];
    let (quote, rest) = match rest.chars().next() {
        Some(q @ ('"' | '\'')) => (Some(q), &rest[1..]),
        _ => (None, rest),
    };
    let end = rest.find(|c: char| quote.map_or(c.is_whitespace() || c == '>', |q| c == q)).unwrap_or(rest.len());
    let classes: Vec<&str> = rest[..end].split_whitespace().collect();
    let has = |c: &str| classes.contains(&c);
    let shown_on_wide = classes.iter().any(|c| {
        c.strip_prefix("d-").and_then(|r| r.split_once('-')).map_or(false, |(bp, disp)| {
            matches!(bp, "sm" | "md" | "lg" | "xl" | "xxl") && disp != "none"
        })
    });
    (has("d-none") && !shown_on_wide)
        || has("modal")
        || has("dropdown-menu")
        || has("visually-hidden")
        || has("sr-only")
        || (has("collapse") && !has("show"))
}

/// 画面には出ない要素（`is_hidden_tag`）を、中身ごと除く。数も返す。`<script>`・`<style>` の中は見ない。
fn strip_hidden(html: &str) -> (String, usize) {
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(html.len());
    let (mut i, mut last, mut removed) = (0usize, 0usize, 0usize);
    while i < lower.len() {
        let Some(lt) = lower[i..].find('<').map(|j| i + j) else { break };
        // コメントは飛ばす。
        if lower[lt..].starts_with("<!--") {
            i = lower[lt + 4..].find("-->").map_or(lower.len(), |j| lt + 4 + j + 3);
            continue;
        }
        let name_start = lt + 1;
        let name_end = (name_start..lower.len())
            .find(|&k| !(bytes[k].is_ascii_alphanumeric() || bytes[k] == b'-'))
            .unwrap_or(lower.len());
        let name = &lower[name_start..name_end];
        let Some(gt) = lower[lt..].find('>').map(|j| lt + j) else { break };
        if name.is_empty() {
            i = gt + 1;
            continue;
        }
        if name == "script" || name == "style" {
            let close = format!("</{name}");
            i = lower[gt..].find(&close).map_or(lower.len(), |j| gt + j + close.len());
            continue;
        }
        if !is_hidden_tag(&lower[lt..=gt]) {
            i = gt + 1;
            continue;
        }
        // 隠れた要素の終わりを探す（同じ名前の入れ子を数える）。
        let end = if VOID_TAGS.contains(&name) || lower[..gt].ends_with('/') {
            Some(gt + 1)
        } else {
            let mut depth = 1usize;
            let mut scan = gt + 1;
            let mut found = None;
            while depth > 0 {
                let o = find_tag(&lower, scan, name);
                let c = find_tag(&lower, scan, &format!("/{name}"));
                match (o, c) {
                    (Some(o), Some(c)) if o < c => {
                        // 同名の開始タグ。自己閉じは数えない。
                        let og = lower[o..].find('>').map_or(lower.len(), |j| o + j);
                        if !lower[..og].ends_with('/') {
                            depth += 1;
                        }
                        scan = og + 1;
                    }
                    (_, Some(c)) => {
                        depth -= 1;
                        let cg = lower[c..].find('>').map_or(lower.len(), |j| c + j);
                        scan = cg + 1;
                        if depth == 0 {
                            found = Some(cg + 1);
                        }
                    }
                    _ => break,
                }
            }
            found
        };
        match end {
            Some(e) => {
                out.push_str(&html[last..lt]);
                last = e;
                i = e;
                removed += 1;
            }
            // 閉じが見つからないときは、触らない。
            None => i = gt + 1,
        }
    }
    out.push_str(&html[last..]);
    (out, removed)
}

/// 隣り合うインライン要素の間に空白を補う（`</span><span>` → `</span> <span>`）。画面では CSS の余白で離れていても、
/// HTML には空白が無く、文字がくっつくため。`<pre>`・`<code>` の中（色づけの `<span>` が並ぶ）は触らない。
fn space_inline_runs(html: &str) -> String {
    const INLINE: [&str; 8] = ["span", "strong", "b", "small", "em", "i", "time", "label"];
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len() + html.len() / 50);
    let mut pos = 0usize;
    let mut code_depth = 0i32;
    while let Some(j) = lower[pos..].find("</") {
        let at = pos + j;
        let name_end = lower[at + 2..].find('>').map(|k| at + 2 + k);
        let Some(ge) = name_end else { break };
        let name = lower[at + 2..ge].trim();
        // pre / code の深さ（開きは、直前までの区間で数える）
        for t in ["<pre", "<code"] {
            code_depth += lower[pos..at].matches(t).count() as i32;
        }
        if name == "pre" || name == "code" {
            code_depth -= 1;
        }
        out.push_str(&html[pos..ge + 1]);
        pos = ge + 1;
        if code_depth <= 0 && INLINE.contains(&name) {
            let after = &lower[pos..];
            if after.starts_with('<') && !after.starts_with("</") {
                let next: String = after[1..].chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
                if INLINE.contains(&next.as_str()) || next == "a" {
                    out.push(' ');
                }
            }
        }
    }
    out.push_str(&html[pos..]);
    out
}

fn main_inner(html: &str) -> Option<&str> {
    let lower = html.to_ascii_lowercase();
    let open = find_tag(&lower, 0, "main")?;
    let start = open + lower[open..].find('>')? + 1;
    let mut depth = 1usize;
    let mut scan = start;
    while depth > 0 {
        let next_open = find_tag(&lower, scan, "main");
        let next_close = find_tag(&lower, scan, "/main");
        match (next_open, next_close) {
            (Some(o), Some(c)) if o < c => {
                depth += 1;
                scan = o + 5;
            }
            (_, Some(c)) => {
                depth -= 1;
                if depth == 0 {
                    let inner = html[start..c].trim();
                    return if inner.is_empty() { None } else { Some(inner) };
                }
                scan = c + 6;
            }
            _ => return None,
        }
    }
    None
}

/// 説明文（alt）の無い画像 `![](…)` を取り除く。旗・ロゴ・矢印などの飾りで、文字として残る情報が無い
/// （長い URL だけが残って、表や本文を読めなくする）。中身の無くなったリンク `[ ](…)` も取り除く。
/// 取り除いた画像の数を返す。コードブロックの中は触らない。
fn drop_decorative_images(md: &str) -> (String, usize) {
    let mut removed = 0usize;
    let mut in_fence = false;
    let mut out = String::with_capacity(md.len());
    for (n, line) in md.split('\n').enumerate() {
        if n > 0 {
            out.push('\n');
        }
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
        }
        if in_fence || !line.contains("![](") {
            out.push_str(line);
            continue;
        }
        let mut rest = line;
        let mut cleaned = String::with_capacity(line.len());
        while let Some(i) = rest.find("![](") {
            cleaned.push_str(&rest[..i]);
            let after = &rest[i + 4..];
            // 宛先: `<…>` か、空白・`)` まで。続く `"title"` があれば、閉じ `)` まで。
            let end = if let Some(inner) = after.strip_prefix('<') {
                inner.find('>').map(|j| 1 + j + 1)
            } else {
                after.find(|c: char| c.is_whitespace() || c == ')')
            };
            let close = end.and_then(|e| after[e..].find(')').map(|k| e + k + 1));
            match close {
                Some(c) => {
                    removed += 1;
                    rest = &after[c..];
                }
                None => {
                    cleaned.push_str("![](");
                    rest = after;
                }
            }
        }
        cleaned.push_str(rest);
        // `[   ](url)`（画像だけだったリンク）を除く。
        let mut tidy = String::with_capacity(cleaned.len());
        let mut r = cleaned.as_str();
        while let Some(i) = r.find('[') {
            let after = &r[i + 1..];
            let close_br = after.find(']');
            let is_empty_link = close_br.map_or(false, |c| {
                after[..c].trim().is_empty() && after[c + 1..].starts_with('(')
            });
            if is_empty_link {
                let c = close_br.unwrap();
                let dest_start = c + 2;
                let end = if after[dest_start..].starts_with('<') {
                    after[dest_start..].find('>').and_then(|j| after[dest_start + j..].find(')').map(|k| dest_start + j + k + 1))
                } else {
                    after[dest_start..].find(')').map(|k| dest_start + k + 1)
                };
                if let Some(e) = end {
                    tidy.push_str(&r[..i]);
                    r = &after[e..];
                    continue;
                }
            }
            tidy.push_str(&r[..i + 1]);
            r = after;
        }
        tidy.push_str(r);
        // 画像だけだった項目・セルの、行頭の空の記号（`- ` だけの行）は、空行にする。
        if tidy.trim() == "-" || tidy.trim() == "*" {
            tidy.clear();
        }
        out.push_str(&tidy);
    }
    (out, removed)
}

/// `skip_chrome`: ページ全体の変換では、サイトのメニュー（`nav`）・フッター（`footer`）・選択ボックス（`select`。
/// 画面では閉じていて、選択肢の文字だけが本文に混ざるため）も飛ばす。
/// 本人がコピーした範囲（貼り付け）は、選んだものなので飛ばさない。
fn converter(skip_chrome: bool) -> htmd::HtmlToMarkdown {
    let mut skip = vec!["script", "style", "noscript", "template", "svg", "iframe", "head"];
    if skip_chrome {
        skip.extend(["nav", "footer", "select"]);
    }
    htmd::HtmlToMarkdown::builder()
        // 箇条書きは `- 項目`、番号つきは `1. 項目`（MrMarkdown の他の出力・書き方に合わせる。既定は `*   項目`）。
        .options(htmd::options::Options {
            bullet_list_marker: htmd::options::BulletListMarker::Dash,
            ul_bullet_spacing: 1,
            ol_number_spacing: 1,
            ..Default::default()
        })
        .skip_tags(skip)
        .build()
}

/// クリップボードの HTML（Web ページ・Word・Excel などからのコピー）を Markdown にする。通信しない。
/// ページ全体の取り込みと違い、`<title>` を見出しにせず、相対リンクも直さない（元の場所が分からない）。
/// 空なら `Err(NO_BODY)`、`MAX_BYTES` を超えれば `Err(TOO_LARGE)`。
pub fn fragment_to_markdown(html: &str) -> Result<String, String> {
    if html.len() > MAX_BYTES {
        return Err(TOO_LARGE.to_string());
    }
    let md = converter(false).convert(&promote_header_rows(html)).map_err(|e| format!("fetch-failed:{e}"))?;
    let (md, _) = drop_decorative_images(md.trim());
    let md = compact_tables(&md);
    if md.is_empty() { Err(NO_BODY.to_string()) } else { Ok(md) }
}

/// ページの変換結果と、何をしたか（注記に出す）。
struct Converted {
    md: String,
    /// `<main>` の中だけを取り込んだ。
    used_main: bool,
    /// `nav` / `footer` を除いた（取り込む範囲に、実際にあった）。
    skipped_chrome: bool,
    /// 説明文（alt）の無い画像を除いた数。
    dropped_images: usize,
    /// 見出しが複数段あり、下の段を見出しにした表の数。
    merged_headers: usize,
    /// 画面には出ない要素（`hidden`・`display:none`・メニュー・ポップアップなど）を除いた数。
    hidden_removed: usize,
}

/// HTML のページを Markdown にする（通信なし）。本文が空なら `Err(NO_BODY)`。
/// - `<main>` があれば、その中だけを変換する（サイト全体のメニューが本文より先に何千行も入るため）。
/// - 本文に見出し（`# `）が 1 つも無く、`<title>` があるときは、それを先頭の見出しにする
///   （題名が `<title>` にしか無いページで、題名が消えないように）。
/// - `base` があれば、相対リンク・画像の URL をそれを基準に絶対にする（URL 取得・保存元つきの保存ページ）。
fn convert_page(html: &str, base: Option<&Url>) -> Result<Converted, String> {
    let (visible, hidden_removed) = strip_hidden(html);
    let main = main_inner(&visible);
    let source = space_inline_runs(main.unwrap_or(&visible));
    let source = source.as_str();
    let lower = source.to_ascii_lowercase();
    let skipped_chrome = ["nav", "footer", "select"].iter().any(|t| find_tag(&lower, 0, t).is_some());
    let (prepared, merged_headers) = promote_header_rows_counted(source);
    let md = converter(true).convert(&prepared).map_err(|e| format!("fetch-failed:{e}"))?;
    let (md, dropped_images) = drop_decorative_images(md.trim());
    let md = compact_tables(&md);
    let md = match base {
        Some(b) => absolutize(md.trim(), b),
        None => md.trim().to_string(),
    };
    if md.trim().is_empty() {
        return Err(NO_BODY.to_string());
    }
    let has_heading = md.lines().any(|l| l.starts_with("# "));
    let md = match page_title(html) {
        Some(title) if !has_heading => format!("# {title}\n\n{md}"),
        _ => md,
    };
    Ok(Converted { md, used_main: main.is_some(), skipped_chrome, dropped_images, merged_headers, hidden_removed })
}

fn html_to_markdown(html: &str, base: Option<&Url>) -> Result<String, String> {
    convert_page(html, base).map(|c| c.md)
}

/// 変換で省いたものの注記（取り込んだページの先頭に出す）。
fn conversion_notes(c: &Converted, ja: bool) -> Vec<String> {
    let mut notes = Vec::new();
    if c.used_main {
        notes.push(if ja {
            "本文（<main>）の中だけを取り込みました".to_string()
        } else {
            "Only the main content (<main>) was imported".to_string()
        });
    }
    if c.skipped_chrome {
        notes.push(if ja {
            "メニュー（nav）・フッター・選択ボックス（select）のうち、ページにあったものは除きました".to_string()
        } else {
            "Navigation (nav), footer and select boxes (select) were left out where the page had them".to_string()
        });
    }
    if c.hidden_removed > 0 {
        let n = c.hidden_removed;
        notes.push(if ja {
            format!("画面には出ない部分（隠し属性・メニュー・ポップアップなど）{n} 個を除きました")
        } else {
            format!("{n} element(s) that the page does not show (hidden attributes, menus, pop-ups) were left out")
        });
    }
    if c.merged_headers > 0 {
        let n = c.merged_headers;
        notes.push(if ja {
            format!("見出しが複数段の表 {n} 個は、いちばん下の段を見出しにし、上の段を本文の先頭の行にしました")
        } else {
            format!("In {n} table(s) with several header rows, the lowest row is the header and the rows above it became the first body rows")
        });
    }
    if c.dropped_images > 0 {
        let n = c.dropped_images;
        notes.push(if ja {
            format!("説明文のない画像（飾り）{n} 個を除きました")
        } else {
            format!("{n} image(s) without a description (decoration) were left out")
        });
    }
    notes
}

/// Chrome などの「ページを完全に保存」が先頭に残す `<!-- saved from url=(0049)https://… -->` から、保存元の URL を取り出す。
/// 括弧の数字は URL の長さ。URL にはハイフンが入る（`premier-league`）ので、終わりの目印には使えない。
fn saved_from_url(html: &str) -> Option<Url> {
    let head = html.get(..html.len().min(4096)).or_else(|| html.get(..html.len().min(4095)))?;
    let lower = head.to_ascii_lowercase();
    let i = lower.find("saved from url=(")? + "saved from url=(".len();
    let after = head.get(i..)?;
    let close = after.find(')')?;
    let rest = after.get(close + 1..)?;
    let by_length = after[..close]
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| rest.get(..n));
    let http = |raw: &str| Url::parse(raw).ok().filter(|u| matches!(u.scheme(), "http" | "https"));
    // 長さで取った候補が URL として読めない・長さが合わないときは、空白までを URL と見る（末尾の `-->` は空白の後ろにある）。
    by_length
        .filter(|u| !u.contains(char::is_whitespace))
        .and_then(http)
        .or_else(|| rest.split_whitespace().next().and_then(http))
}

/// 本文に、元の場所が分からないまま残った相対リンク・画像があるか。
fn has_relative_links(md: &str) -> bool {
    md.split("](").skip(1).any(|rest| {
        let dest: String = rest.chars().take_while(|c| !c.is_whitespace() && *c != ')').collect();
        !(dest.is_empty() || dest.starts_with('#') || Url::parse(&dest).is_ok())
    })
}

/// HTML ファイル（`.html` / `.htm`。ブラウザで「ページを保存」したもの）を Markdown にする。通信しない。
/// 文字コードは、BOM → `<meta>` の順（ファイルにはヘッダが無い）。保存元の URL が残っていれば、相対リンクの基準にする。
pub fn file_to_markdown(bytes: &[u8], lang: Lang) -> Result<String, String> {
    if bytes.len() > MAX_BYTES {
        return Err(TOO_LARGE.to_string());
    }
    let dec = decode_html(bytes, None);
    let base = saved_from_url(&dec.text);
    let converted = convert_page(&dec.text, base.as_ref())?;
    let body = converted.md.clone();
    let ja = lang == Lang::Ja;
    let mut notes: Vec<String> = Vec::new();
    if let Some(b) = &base {
        notes.push(if ja {
            format!("保存元: {b}（相対リンク・画像は、これを基準に直しました）")
        } else {
            format!("Saved from: {b} (relative links and images were resolved against it)")
        });
    } else if has_relative_links(&body) {
        notes.push(if ja {
            "保存元が分からないため、相対リンク・画像はそのままです".to_string()
        } else {
            "The original location is unknown, so relative links and images are left as they are".to_string()
        });
    }
    if dec.encoding != "UTF-8" {
        notes.push(if ja { format!("{} として読みました", dec.encoding) } else { format!("Read as {}", dec.encoding) });
    }
    if dec.had_errors {
        notes.push(if ja {
            "読み取れない文字があり、置き換えました".to_string()
        } else {
            "Some characters could not be read and were replaced".to_string()
        });
    }
    notes.extend(conversion_notes(&converted, ja));
    if body.contains("![") {
        notes.push(if ja {
            "画像は取り込まず、URL のまま残しています（開いた文書のプレビューは、その URL を読みに行きます）".to_string()
        } else {
            "Images were not imported; they stay as URLs (the preview of the opened document loads those URLs)".to_string()
        });
    }
    let mut out = callout(lang, &notes);
    out.push_str(&body);
    out.push('\n');
    Ok(out)
}

/// 貼り付けた HTML 文書のソース（「ページのソースを表示」からのコピー）を Markdown にする。通信しない。
/// `<title>` を見出しにし、保存元の URL があれば相対リンクを直す。注記は付けない（貼る文章に混ぜない）。
pub fn source_to_markdown(html: &str) -> Result<String, String> {
    if html.len() > MAX_BYTES {
        return Err(TOO_LARGE.to_string());
    }
    let base = saved_from_url(html);
    html_to_markdown(html, base.as_ref())
}

fn page(fetched: &Fetched, start: &Url, secs: u64, lang: Lang) -> Result<String, String> {
    let dec = decode_html(&fetched.bytes, fetched.content_type.as_deref());
    let converted = convert_page(&dec.text, Some(&fetched.final_url))?;
    let body = converted.md.clone();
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
    notes.extend(conversion_notes(&converted, ja));
    if body.contains("![") {
        notes.push(if ja {
            "画像は取得せず、URL のまま残しています（開いた文書のプレビューは、その URL を読みに行きます）".to_string()
        } else {
            "Images were not fetched; they stay as URLs (the preview of the opened document loads those URLs)".to_string()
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
        let md = html_to_markdown(html, Some(&base())).unwrap();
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
        let md = html_to_markdown(html, Some(&base())).unwrap();
        // 実体参照は解け、Markdown の特殊文字（`&` など）は htmd がエスケープする（表示では `&` に戻る）。
        assert!(md.starts_with("# Example \\& Domain\n\n本文"), "{md}");
        // 題名に Markdown の記号があっても、見出しを壊さない。
        let md = html_to_markdown("<title>*強調* と # 記号</title><p>本文</p>", Some(&base())).unwrap();
        assert!(md.starts_with("# \\*強調\\* と # 記号\n\n"), "{md}");
        // `<title>` が無い・空なら、何も足さない。
        assert_eq!(html_to_markdown("<body><p>本文</p></body>", Some(&base())).unwrap(), "本文");
        assert_eq!(html_to_markdown("<head><title> </title></head><body><p>本文</p></body>", Some(&base())).unwrap(), "本文");
        // 大文字の `<TITLE>`、改行・空白の入った題名。
        let md = html_to_markdown("<HEAD><TITLE>\n  二行\n  の題名 </TITLE></HEAD><BODY><P>本文</P></BODY>", Some(&base())).unwrap();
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
        let md = html_to_markdown(html, Some(&base())).unwrap();
        assert!(md.contains("| 選手") && md.contains("| A"), "{md}");
    }

    #[test]
    fn a_saved_html_file_becomes_markdown_with_notes_and_a_base_from_the_save_comment() {
        let html = "<!DOCTYPE html>\n<!-- saved from url=(0035)https://example.com/dir/page.html -->\n\
            <html><head><meta charset=\"utf-8\"><title>保存したページ</title></head>\
            <body><p>本文 <a href=\"../x\">リンク</a></p><img src=\"p.png\" alt=\"図\"></body></html>";
        let md = file_to_markdown(html.as_bytes(), Lang::Ja).unwrap();
        assert!(md.starts_with("> [!NOTE]\n"), "{md}");
        assert!(md.contains("保存元: https://example.com/dir/page.html"), "{md}");
        assert!(md.contains("# 保存したページ"), "{md}");
        assert!(md.contains("[リンク](https://example.com/x)"), "{md}");
        assert!(md.contains("![図](https://example.com/dir/p.png)"), "{md}");
        assert!(md.contains("画像は取り込まず"), "{md}");
    }

    #[test]
    fn a_saved_file_without_its_origin_says_relative_links_are_left_alone() {
        let html = "<html><body><p><a href=\"/rel\">リンク</a></p></body></html>";
        let md = file_to_markdown(html.as_bytes(), Lang::Ja).unwrap();
        assert!(md.contains("保存元が分からないため") && md.contains("[リンク](/rel)"), "{md}");
        // 絶対リンクだけなら、その注記は出ない（注記そのものも無い）。
        let abs = "<html><body><p><a href=\"https://a.example/\">リンク</a></p></body></html>";
        assert!(!file_to_markdown(abs.as_bytes(), Lang::Ja).unwrap().contains("[!NOTE]"));
        // Shift-JIS（meta 宣言）は、読み方を注記する。
        let mut sj = b"<html><head><meta charset=\"shift_jis\"></head><body><p>".to_vec();
        sj.extend_from_slice(&encoding_rs::SHIFT_JIS.encode("日本語").0);
        sj.extend_from_slice(b"</p></body></html>");
        let md = file_to_markdown(&sj, Lang::Ja).unwrap();
        assert!(md.contains("日本語") && md.contains("Shift_JIS として読みました"), "{md}");
        // 空・大きすぎ
        assert_eq!(file_to_markdown(b"<html><body></body></html>", Lang::Ja).unwrap_err(), NO_BODY);
        assert_eq!(file_to_markdown(&vec![b' '; MAX_BYTES + 1], Lang::Ja).unwrap_err(), TOO_LARGE);
    }

    #[test]
    fn saved_from_comments_are_read_only_when_they_are_http_urls() {
        assert_eq!(saved_from_url("<!-- saved from url=(0022)https://a.example/x -->").unwrap().as_str(), "https://a.example/x");
        assert!(saved_from_url("<!-- saved from url=(0014)file:///tmp/a -->").is_none());
        assert!(saved_from_url("<html></html>").is_none());
        assert!(saved_from_url("<!-- saved from url=(0000)").is_none());
    }

    #[test]
    fn pasted_page_source_becomes_markdown_with_the_title_and_no_notes() {
        let src = "<!DOCTYPE html><html><head><title>題名</title></head><body><ul><li>一</li></ul></body></html>";
        let md = source_to_markdown(src).unwrap();
        assert!(md.starts_with("# 題名\n\n- 一"), "{md}");
        assert!(!md.contains("[!NOTE]"), "{md}");
    }

    #[test]
    fn a_table_with_two_header_rows_keeps_the_column_names_and_loses_nothing() {
        let html = "<table><thead><tr><th>グループ</th><th colspan=2>金額</th></tr><tr><th>選手</th><th>週給</th><th>年俸</th></tr></thead>\
            <tbody><tr><td>A</td><td>1</td><td>2</td></tr></tbody><tfoot><tr><td>計</td><td>1</td><td>2</td></tr></tfoot></table>";
        let md = fragment_to_markdown(html).unwrap();
        let lines: Vec<&str> = md.lines().filter(|l| l.starts_with('|')).collect();
        assert_eq!(lines[0], "| 選手 | 週給 | 年俸 |", "{md}");
        // 数字だけの最後の列（年俸）は右そろえ。
        assert_eq!(lines[1], "| --- | --- | ---: |", "{md}");
        assert!(lines[2].starts_with("| グループ |") && lines[2].contains("金額"), "上の段は本文の先頭の行: {md}");
        assert!(lines.iter().any(|l| l.starts_with("| A |")), "{md}");
        // 数える
        assert_eq!(promote_header_rows_counted(html).1, 1);
        assert_eq!(promote_header_rows_counted("<table><tr><td>a</td></tr></table>").1, 0);
        // thead が 1 行だけの表には触らない。
        let one = "<table><thead><tr><th>見</th></tr></thead><tbody><tr><td>本</td></tr></tbody></table>";
        assert_eq!(promote_header_rows(one), one);
    }

    #[test]
    fn table_padding_is_squeezed_without_touching_code_or_escaped_pipes() {
        let md = "- 項目\n\n  | 名前                  | メモ     |\n  | --------------------- | :------: |\n  | a\\|b                | x   y    |\n\n```\n|   a   |   b   |\n```\n";
        let out = compact_tables(md);
        assert!(out.contains("  | 名前 | メモ |\n  | --- | :---: |\n  | a\\|b | x y |"), "{out}");
        assert!(out.contains("|   a   |   b   |"), "コードブロックの中はそのまま: {out}");
        assert_eq!(compact_tables("普通の文 | と縦線"), "普通の文 | と縦線");
    }

    #[test]
    fn a_header_that_spans_columns_is_padded_so_it_sits_over_the_right_columns() {
        let html = "<table><thead><tr><th></th><th colspan=2>給与</th><th colspan=\"2\">賞与</th></tr>\
            <tr><th>選手</th><th>週</th><th>年</th><th>週</th><th>年</th></tr></thead>\
            <tbody><tr><td>A</td><td>1</td><td>2</td><td>3</td><td>4</td></tr></tbody></table>";
        let md = fragment_to_markdown(html).unwrap();
        let rows: Vec<&str> = md.lines().filter(|l| l.starts_with('|')).collect();
        assert_eq!(rows[0], "| 選手 | 週 | 年 | 週 | 年 |", "{md}");
        // 上の段: 空 | 給与 | 空 | 賞与 | 空（またがる分の空のセルを補う）。5 列に揃う。
        assert_eq!(rows[2], "|  | 給与 |  | 賞与 |  |", "{md}");
        assert!(rows.iter().all(|r| r.matches('|').count() == 6), "全行 5 列: {md}");
        // 値が 1・巨大・壊れた colspan
        assert_eq!(colspan_of("<td>"), 1);
        assert_eq!(colspan_of("<td colspan=3>"), 3);
        assert_eq!(colspan_of("<td colspan='4' class=x>"), 4);
        assert_eq!(colspan_of("<td colspan=999999>"), 100);
        assert_eq!(colspan_of("<td colspan=abc>"), 1);
        assert_eq!(colspan_of("<td colspan=0>"), 1);
        // 表の外のセルや、入れ子の表には触らない。
        let nested = "<table><tr><td colspan=2><table><tr><td colspan=3>x</td></tr></table></td></tr></table>";
        assert_eq!(expand_colspans(nested), nested);
    }

    #[test]
    fn columns_of_numbers_are_right_aligned_and_the_rest_are_not() {
        let md = "| 選手 | 年俸 | 契約 | 年数 |\n| --- | --- | --- | --- |\n| A | £ 5,850,000 | Dec 5, 2026 | 2 |\n| B | £ 1,560,000 | Dec 4, 2026 | 6 |\n| C | -1,000 | 2026-12-08 | 3 |\n";
        let out = compact_tables(md);
        assert!(out.contains("| --- | ---: | --- | ---: |"), "{out}");
        // 数字のセルは 8 割以上。見出しのような文字が 1 個混ざるだけなら右そろえのまま。
        let mixed = "| 項 | 値 |\n| --- | --- |\n| 説明 | 注 |\n| a | 1 |\n| b | 2 |\n| c | 3 |\n| d | 4 |\n| e | 5 |\n";
        assert!(compact_tables(mixed).contains("| --- | ---: |"), "{}", compact_tables(mixed));
        // 2 個未満・半分が文字なら右そろえにしない。左右を指定済みの列は尊重する。
        assert!(compact_tables("| a |\n| --- |\n| 1 |\n").contains("| --- |"));
        assert!(!compact_tables("| a |\n| --- |\n| 1 |\n").contains("---:"));
        assert!(compact_tables("| a | b |\n| :--- | :---: |\n| x | y |\n").contains("| :--- | :---: |"));
        // 数字の判定
        for n in ["1", "£ 90,000", "-1,000", "12.5%", "(1,000)", "¥ 1,000"] {
            assert!(is_numeric_cell(n), "{n}");
        }
        for n in ["", "Dec 5, 2026", "2026-12-08", "03-1234", "abc", "1a", "-"] {
            assert!(!is_numeric_cell(n), "{n}");
        }
    }

    #[test]
    fn only_the_main_element_is_used_and_menus_and_footers_are_left_out() {
        let html = "<html><head><title>T</title></head><body><nav><ul><li><a href=\"/x\">メニュー</a></li></ul></nav>\
            <main><h1>本題</h1><p>本文</p><footer>記事のフッター</footer></main><footer>サイトのフッター</footer></body></html>";
        let c = convert_page(html, None).unwrap();
        assert!(c.md.contains("# 本題") && c.md.contains("本文"), "{}", c.md);
        assert!(!c.md.contains("メニュー") && !c.md.contains("サイトのフッター") && !c.md.contains("記事のフッター"), "{}", c.md);
        assert!(c.used_main && c.skipped_chrome);
        // main が無ければ、全体（nav と footer は除く）。
        let c = convert_page("<body><nav>メニュー</nav><p>本文</p><footer>下</footer></body>", None).unwrap();
        assert_eq!(c.md, "本文");
        assert!(!c.used_main && c.skipped_chrome);
        // 空の main・入れ子の main
        assert!(main_inner("<main> </main>").is_none());
        assert_eq!(main_inner("<main>a<main>b</main>c</main>"), Some("a<main>b</main>c"));
        assert!(main_inner("<main>閉じない").is_none());
        // 貼り付け（選んだ範囲）は nav も footer も落とさない。
        assert!(fragment_to_markdown("<nav><a href=\"/\">選んだ</a></nav>").unwrap().contains("選んだ"));
    }

    #[test]
    fn select_boxes_leave_no_option_text_in_a_converted_page() {
        let html = "<table><thead><tr><th>期限<select><option>2027</option><option>2028</option></select></th><th>名</th></tr></thead><tbody><tr><td>1</td><td>A</td></tr></tbody></table>";
        let c = convert_page(&format!("<body><main>{html}</main></body>"), None).unwrap();
        assert!(c.md.contains("| 期限 | 名 |") && !c.md.contains("2027"), "{}", c.md);
        assert!(c.skipped_chrome);
    }

    #[test]
    fn parts_the_page_does_not_show_are_dropped_with_their_contents() {
        let html = "<body><main><div class=\"modal fade\"><p>ログイン</p><div><p>入れ子</p></div></div>\
            <p>本文</p><div hidden><p>隠し属性</p></div><span aria-hidden=\"true\">★</span>\
            <div style=\"color:red; display: none\">消す</div><ul class=\"dropdown-menu\"><li>メニュー</li></ul>\
            <div class=\"d-none\">小さい画面にだけ無い</div><div class=\"d-none d-md-block\"><p>広い画面では出る</p></div>\
            <div class=\"collapse\">閉じている</div><div class=\"collapse show\">開いている</div>\
            <input type=\"hidden\" name=\"t\" value=\"x\"><br/><script>var s='<div hidden>';</script><p>末尾</p></main></body>";
        let (out, n) = strip_hidden(html);
        assert_eq!(n, 7, "{out}");
        for gone in ["ログイン", "入れ子", "隠し属性", "★", "消す", "メニュー", "小さい画面", "閉じている"] {
            assert!(!out.contains(gone), "{gone}: {out}");
        }
        for kept in ["本文", "広い画面では出る", "開いている", "末尾", "type=\"hidden\"", "var s="] {
            assert!(out.contains(kept), "{kept}: {out}");
        }
        // 閉じていない要素・属性の名前の一部（`hiddenness`）・本文中の語は触らない。
        let odd = "<div hidden>閉じない<p>本文</p>";
        assert_eq!(strip_hidden(odd), (odd.to_string(), 0));
        let word = "<p data-hiddenness=\"1\" class=\"modality\">hidden modal</p>";
        assert_eq!(strip_hidden(word).1, 0);
        // 変換全体でも効く。数は注記に出る。
        let c = convert_page(html, None).unwrap();
        assert!(c.md.contains("本文") && !c.md.contains("ログイン") && c.hidden_removed == 7, "{}", c.md);
        assert!(conversion_notes(&c, true).iter().any(|n| n.contains("画面には出ない部分") && n.contains('7')));
        // 貼り付けた選択範囲には触らない（画面に出ていたものだけが選ばれているため）。
        assert!(fragment_to_markdown("<div hidden>選んだ</div>").unwrap().contains("選んだ"));
    }

    #[test]
    fn inline_runs_get_a_space_but_code_is_left_alone() {
        assert_eq!(space_inline_runs("<span>for</span><span>Spotrac</span>"), "<span>for</span> <span>Spotrac</span>");
        assert_eq!(space_inline_runs("<strong>太</strong><a href=\"/x\">リンク</a>"), "<strong>太</strong> <a href=\"/x\">リンク</a>");
        let code = "<pre><span>def</span><span>x</span></pre><code><b>a</b><i>b</i></code>";
        assert_eq!(space_inline_runs(code), code);
        // 閉じタグの後が文字なら、何も足さない。
        assert_eq!(space_inline_runs("<b>a</b>b"), "<b>a</b>b");
        assert_eq!(space_inline_runs("</"), "</");
        // pre の後ろでは、また足す。
        assert!(space_inline_runs("<pre>x</pre><span>a</span><span>b</span>").ends_with("<span>a</span> <span>b</span>"));
    }

    #[test]
    fn images_without_a_description_are_dropped_and_the_rest_stay() {
        let md = "[ ![](<./a b/logo.svg>) ](https://x.example/) 本文 ![](x.png \"t\") ![図](keep.png)\n\n- ![](icon.svg)\n\n```\n![](in-code.png)\n```\n";
        let (out, n) = drop_decorative_images(md);
        assert_eq!(n, 3, "{out}");
        assert!(out.contains("本文") && out.contains("![図](keep.png)"), "{out}");
        assert!(!out.contains("logo.svg") && !out.contains("x.png") && !out.contains("icon.svg"), "{out}");
        assert!(!out.contains("](https://x.example/)"), "画像だけだったリンクは残さない: {out}");
        assert!(out.contains("![](in-code.png)"), "コードブロックの中はそのまま: {out}");
        assert_eq!(drop_decorative_images("画像なし").1, 0);
    }

    #[test]
    fn saved_from_reads_urls_that_contain_hyphens() {
        let u = "https://www.capology.com/uk/premier-league/contract-extensions/";
        let html = format!("<!DOCTYPE html>\n<!-- saved from url=({:04}){u} -->\n<html>", u.len());
        assert_eq!(saved_from_url(&html).unwrap().as_str(), u);
        // 数字が合わなくても、空白までを URL と見る。
        assert_eq!(saved_from_url(&format!("<!-- saved from url=(0001){u} -->")).unwrap().as_str(), u);
    }

    #[test]
    fn tables_and_code_survive() {
        let html = "<table><thead><tr><th>言語</th><th>年</th></tr></thead><tbody><tr><td>Rust</td><td>2010</td></tr></tbody></table>\
            <pre><code>let x = 1;\n</code></pre>";
        let md = html_to_markdown(html, Some(&base())).unwrap();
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
        assert_eq!(html_to_markdown(spa, Some(&base())).unwrap_err(), NO_BODY);
        assert_eq!(html_to_markdown("", Some(&base())).unwrap_err(), NO_BODY);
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
        assert!(md.contains("画像は取得せず、URL のまま残しています（開いた文書のプレビューは"), "{md}");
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
