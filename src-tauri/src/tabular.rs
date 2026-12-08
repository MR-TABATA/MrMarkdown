//! CSV / TSV を Markdown の表にして *読む* ための変換。
//!
//! anydoc にも CSV の変換はあるが、使わない（設計書 `Spec/MrMarkdown/csv-import/design.md`）。
//! 試験で分かったこと:
//! - 文字コードは UTF-8 でなければ Windows-1252 として読む。**日本語 Excel の CSV（Shift-JIS）が、
//!   エラーも出さずに化ける。**
//! - 読めない行は黙って捨て、列数が合わない行があると**見出しの判定が崩れる**。
//!   引用符が閉じていない行は、次の行まで 1 つのセルに飲み込まれる。
//!
//! ここでは、読み方（文字コード・区切り）を自分で決めるので、**注記と表が食い違わない。**
//! 読み飛ばし・読み違えの疑いは、黙らずに文書の先頭へ注記する（消しやすい引用の形）。

use csv::ReaderBuilder;

/// 結果が空だったときの理由。`lib.rs` の `EMPTY_CONVERSION` と同じ値にする。
pub const EMPTY: &str = "empty-conversion";

/// 注記に列挙する行の上限。これを超えた分は「ほか N 行」にまとめる。
const MAX_LISTED: usize = 20;

/// 表に出す行数の上限（見出しを除く）。これを超えたら先頭だけにして注記する（JSON と同じ値）。
pub(crate) const MAX_ROWS: usize = 10_000;

/// 区切り文字を決めるときに見る、先頭の行数。
const SNIFF_RECORDS: usize = 100;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    Ja,
    En,
}

impl Lang {
    pub fn from_code(code: Option<&str>) -> Lang {
        match code {
            Some(c) if c.starts_with("ja") => Lang::Ja,
            _ => Lang::En,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Encoding {
    Utf8,
    Utf16,
    /// `lossy` は、読み取れない文字があって置き換えたとき。
    ShiftJis { lossy: bool },
    /// Shift-JIS としては日本語に読めなかったとき（欧文の CSV など）の落とし先。
    Windows1252,
}

/// 日本語として読めたか。Shift-JIS で読んだ結果に、日本語の文字（かな・漢字・全角）が、
/// 疑わしい文字（置き換え文字・半角カナ）より多ければ、日本語と見なす。欧文の CSV を
/// Shift-JIS で読むと、置き換え文字や半角カナ（0xA1–0xDF の 1 バイト）が出やすい。
fn looks_japanese(decoded: &str) -> bool {
    let mut jp = 0usize;
    let mut suspicious = 0usize;
    for c in decoded.chars() {
        match c {
            '\u{FFFD}' | '\u{FF61}'..='\u{FF9F}' => suspicious += 1,
            '\u{3040}'..='\u{30FF}' | '\u{3400}'..='\u{9FFF}' | '\u{FF01}'..='\u{FF60}' => jp += 1,
            _ => {}
        }
    }
    jp > suspicious
}

/// バイト列を文字列にする。BOM（UTF-8・UTF-16）→ UTF-8 → Shift-JIS（日本語に読めたとき）→ Windows-1252。
pub(crate) fn decode(bytes: &[u8]) -> (String, Encoding) {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let (s, _, _) = encoding_rs::UTF_16LE.decode(bytes);
        return (s.into_owned(), Encoding::Utf16);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let (s, _, _) = encoding_rs::UTF_16BE.decode(bytes);
        return (s.into_owned(), Encoding::Utf16);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if let Ok(s) = std::str::from_utf8(bytes) {
        return (s.to_string(), Encoding::Utf8);
    }
    // encoding_rs の SHIFT_JIS は、Windows の CP932（Excel の既定）を含む。
    let (s, _, had_errors) = encoding_rs::SHIFT_JIS.decode(bytes);
    if looks_japanese(&s) {
        return (s.into_owned(), Encoding::ShiftJis { lossy: had_errors });
    }
    // 日本語に読めない: 欧文の CSV（é・ü など）。1 バイト 1 文字の Windows-1252 は、どんなバイトも読める。
    let (s, _, _) = encoding_rs::WINDOWS_1252.decode(bytes);
    (s.into_owned(), Encoding::Windows1252)
}

fn read_records(text: &str, delimiter: u8, limit: usize) -> Vec<csv::StringRecord> {
    let mut reader = ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .delimiter(delimiter)
        .from_reader(text.as_bytes());
    reader.records().filter_map(Result::ok).take(limit).collect()
}

/// 区切り文字を、先頭の行の列数のそろい方で決める（引用符の中の区切りは数えない）。
/// どれも 2 列以上にそろわなければ、カンマ（1 列の表）。同点ならカンマ・タブ・`;`・`|` の順。
fn sniff_delimiter(text: &str) -> u8 {
    let mut best: (usize, u8) = (0, b',');
    for d in [b',', b'\t', b';', b'|'] {
        let records = read_records(text, d, SNIFF_RECORDS);
        let mut counts: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        for r in &records {
            *counts.entry(r.len()).or_insert(0) += 1;
        }
        // 最も多い列数と、その行数。1 列は「区切れていない」ので数えない。
        let modal = counts.iter().filter(|(n, _)| **n >= 2).max_by_key(|(n, c)| (**c, **n));
        if let Some((_, matching)) = modal {
            if *matching > best.0 {
                best = (*matching, d);
            }
        }
    }
    best.1
}

/// 表のセルに入れる形にする（制御文字を除き、改行は `<br>`、`|` は `\|`）。
pub(crate) fn cell(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    continue;
                }
                out.push_str("<br>");
            }
            '\n' => out.push_str("<br>"),
            '|' => out.push_str("\\|"),
            c if c.is_control() && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}

struct Notes {
    lang: Lang,
    lines: Vec<String>,
}

impl Notes {
    fn push(&mut self, ja: String, en: String) {
        self.lines.push(if self.lang == Lang::Ja { ja } else { en });
    }
}

/// CSV / TSV を Markdown の表にする。`tab` は拡張子が `.tsv` のとき（区切りはタブに決める）。
/// 空なら `Err(EMPTY)`。先頭の行を見出しとして扱う。
pub fn to_markdown(bytes: &[u8], tab: bool, lang: Lang) -> Result<String, String> {
    let (text, encoding) = decode(bytes);
    let delimiter = if tab { b'\t' } else { sniff_delimiter(&text) };
    build(&text, encoding, delimiter, lang)
}

/// すでに Markdown の表（または取り込みの注記）になっているテキストを、もう一度表にしようとしたとき。
pub const ALREADY_TABLE: &str = "already-a-table";

/// クリップボードで「表にできない」とき（普通の文章など）の理由。
pub const NOT_A_TABLE: &str = "not-a-table";

/// クリップボードのテキストを表にする。**ファイルより厳しく**判定する（文章を壊さないため）:
/// - タブ区切りで 2 列以上なら、1 行だけでも表にする（Excel・スプレッドシートのコピーはこれ）。
/// - カンマ・`;`・`|` 区切りは、同じ列数（2 列以上）の行が 2 行以上のときだけ。
///   「りんご, みかん, ぶどう」のような 1 行の文章は表にしない。
/// どちらでもなければ `Err(NOT_A_TABLE)`。空なら `Err(EMPTY)`。
pub fn from_clipboard(text: &str, lang: Lang) -> Result<String, String> {
    if text.trim().is_empty() {
        return Err(EMPTY.to_string());
    }
    // すでに Markdown の表なら、もう一度は表にしない。`|` 区切りの文字列として読み直すと、見出しが
    // 1 つのセルになり、注記だらけの崩れた表ができる（画面で実際に起きた）。
    let mut lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    // 先頭が取り込みの注記（`> [!NOTE]`）なら、その引用の行は数えない。**`>` で始まる行を、一般に
    // Markdown の表と見なさない**（引用ブロックの中のタブ区切りまで断ってしまうため）。
    if lines.first().map_or(false, |l| l.starts_with("> [!NOTE]")) {
        lines.retain(|l| !l.starts_with('>'));
    }
    let pipes = lines.iter().filter(|l| l.starts_with('|')).count();
    if !lines.is_empty() && pipes * 2 >= lines.len() {
        return Err(ALREADY_TABLE.to_string());
    }
    // JSON として読めるなら、JSON の表にする（カンマ区切りと取り違えない）。整形された JSON は
    // 1 行ずつが `"key": "value",` で、カンマ区切りの表に見えてしまう。
    let head = text.trim_start();
    if head.starts_with('[') || head.starts_with('{') {
        match crate::jsontable::from_text(text, lang) {
            Ok(md) => return Ok(md),
            // JSON だが表にできない形（配列の配列など）は、そのまま断る。
            Err(e) if e == NOT_A_TABLE || e == EMPTY => return Err(e),
            // JSON として読めない（Markdown のリンクや、途中までの選択）は、下の判定へ。
            Err(_) => {}
        }
    }
    // JSON として読めなかった整形 JSON の断片（途中から選んだもの）は、行末のカンマが 2 列目を作り、
    // カンマ区切りの表に見える。`"キー": 値` の行が半分以上なら、JSON の断片として断る。
    // （JSON として正しく読めるものは、上で表にしてある。この判定は、その後。）
    let members = lines.iter().filter(|l| is_json_member(l)).count();
    if !lines.is_empty() && members * 2 >= lines.len() {
        return Err(NOT_A_TABLE.to_string());
    }
    let mut best: Option<(usize, u8)> = None;
    // `|` は候補に入れない（Markdown の表の区切りであり、貼る価値のある `|` 区切りは稀）。
    for d in [b'\t', b',', b';'] {
        let records = read_records(text, d, SNIFF_RECORDS);
        let mut counts: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        for r in &records {
            *counts.entry(r.len()).or_insert(0) += 1;
        }
        let Some((_, matching)) = counts.iter().filter(|(n, _)| **n >= 2).max_by_key(|(n, c)| (**c, **n)) else {
            continue;
        };
        let needed = if d == b'\t' { 1 } else { 2 };
        // 列数のそろった行が、全体の 6 割以上あること。2 行そろうだけでは、整形された JSON や
        // コードの断片まで表にしてしまう。
        let mostly = *matching * 10 >= records.len() * 6;
        if *matching >= needed && mostly && best.map_or(true, |(m, _)| *matching > m) {
            best = Some((*matching, d));
        }
    }
    match best {
        Some((_, d)) => build(text, Encoding::Utf8, d, lang),
        None => Err(NOT_A_TABLE.to_string()),
    }
}

/// `"key": 値` の形の行か（整形された JSON のオブジェクトの 1 行）。
fn is_json_member(line: &str) -> bool {
    let t = line.trim_start();
    let Some(rest) = t.strip_prefix('"') else { return false };
    match rest.find('"') {
        Some(j) => rest[j + 1..].trim_start().starts_with(':'),
        None => false,
    }
}

/// セルの中の続きの行（2 行目以降）が、区切りで見出しと同じ列数に分かれるなら、後ろの行を飲み込んだ疑い。
/// 閉じた複数行のセル（「東京\n都内」のような住所）は、続きの行に区切りを含まないのがふつう。
fn looks_swallowed(field: &str, delimiter: u8, header_len: usize) -> bool {
    let need = header_len.max(2);
    field.split('\n').skip(1).any(|l| l.split(delimiter as char).count() >= need)
}

/// 最後のレコードを読み終えたとき、引用符が開いたままか。フィールドの先頭の `"` で開き、`""` は文字としての引用符、
/// 単独の `"` で閉じる。行末の文字では判定しない（`"東京\n都内",1000` のように、閉じたあとに別の列が続くため）。
fn ends_inside_quote(raw: &str, delimiter: u8) -> bool {
    let mut in_quote = false;
    let mut at_field_start = true;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quote {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                } else {
                    in_quote = false;
                }
            }
        } else if c == '"' && at_field_start {
            in_quote = true;
            at_field_start = false;
        } else if c == delimiter as char || c == '\n' || c == '\r' {
            at_field_start = true;
        } else {
            at_field_start = false;
        }
    }
    in_quote
}

fn build(text: &str, encoding: Encoding, delimiter: u8, lang: Lang) -> Result<String, String> {
    let mut reader = ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .delimiter(delimiter)
        .from_reader(text.as_bytes());

    let mut notes = Notes { lang, lines: Vec::new() };
    let mut lines: Vec<u64> = Vec::new(); // 表に入れたレコードの行番号（body と同じ並び）
    let mut body: Vec<Vec<String>> = Vec::new();
    let mut total = 0usize; // 全レコード数（上限を超えた分も数える）
    let mut header_len = 0usize;
    let mut unreadable: Vec<(u64, String)> = Vec::new();
    let mut swallowed: Vec<u64> = Vec::new(); // 後ろの行を飲み込んだ疑いのあるレコードの行
    let mut last: Option<(u64, u64, bool)> = None; // 最後のレコードの (行, バイト位置, 改行を含むか)

    for record in reader.records() {
        match record {
            Ok(r) => {
                let (line, byte) = r.position().map(|p| (p.line(), p.byte())).unwrap_or((0, 0));
                let multiline = r.iter().any(|f| f.contains('\n'));
                if total == 0 {
                    header_len = r.len();
                }
                if multiline && r.iter().any(|f| looks_swallowed(f, delimiter, header_len)) {
                    swallowed.push(line);
                }
                last = Some((line, byte, multiline));
                total += 1;
                if body.len() <= MAX_ROWS {
                    lines.push(line);
                    body.push(r.iter().map(cell).collect());
                }
            }
            Err(e) => unreadable.push((e.position().map(|p| p.line()).unwrap_or(0), e.to_string())),
        }
    }
    if body.is_empty() {
        return Err(EMPTY.to_string());
    }

    match encoding {
        Encoding::ShiftJis { lossy } => {
            notes.push("Shift-JIS として読みました".into(), "Read as Shift-JIS".into());
            if lossy {
                notes.push(
                    "読み取れない文字があり、置き換えました".into(),
                    "Some characters could not be read and were replaced".into(),
                );
            }
        }
        Encoding::Windows1252 => notes.push(
            "Windows-1252 として読みました（Shift-JIS としては日本語に読めませんでした）".into(),
            "Read as Windows-1252 (it did not read as Japanese Shift-JIS)".into(),
        ),
        _ => {}
    }
    if total - 1 > MAX_ROWS {
        let rows = total - 1;
        notes.push(
            format!("{rows} 行のうち、先頭の {MAX_ROWS} 行だけを表にしました"),
            format!("Showing the first {MAX_ROWS} of {rows} rows"),
        );
    }
    for (line, reason) in unreadable.iter().take(MAX_LISTED) {
        notes.push(
            format!("{line} 行目: 読めず、読み飛ばしました（{reason}）"),
            format!("Line {line}: could not be read and was skipped ({reason})"),
        );
    }
    if unreadable.len() > MAX_LISTED {
        let more = unreadable.len() - MAX_LISTED;
        notes.push(
            format!("ほか {more} 行も読み飛ばしました"),
            format!("{more} more row(s) were also skipped"),
        );
    }

    // 引用符が閉じていないと、そこから後ろが 1 つのセルになる。(1) 途中のレコード: セルの続きの行が
    // 見出しと同じ列数に分かれるなら疑う。(2) 最後のレコード: 読み終えた時点で引用符が開いたままなら疑う（`ends_inside_quote`）。
    if let Some((line, byte, true)) = last {
        let raw = text.get(byte as usize..).unwrap_or("");
        if ends_inside_quote(raw, delimiter) && !swallowed.contains(&line) {
            swallowed.push(line);
        }
    }
    for line in swallowed.iter().take(MAX_LISTED) {
        notes.push(
            format!("{line} 行目: 引用符が閉じていない可能性があります（後ろの行が 1 つのセルに入っています）"),
            format!("Line {line}: a quote may be unclosed (the following lines are inside one cell)"),
        );
    }

    let header_len = body[0].len();
    let width = body.iter().map(Vec::len).max().unwrap_or(0).max(1);
    let mismatched: Vec<(u64, usize)> = body
        .iter()
        .zip(&lines)
        .skip(1)
        .filter(|(r, _)| r.len() != header_len)
        .map(|(r, l)| (*l, r.len()))
        .collect();
    for (line, n) in mismatched.iter().take(MAX_LISTED) {
        notes.push(
            format!("{line} 行目: 列数が合いません（{n} 列・見出しは {header_len} 列）"),
            format!("Line {line}: column count differs ({n} columns; the header has {header_len})"),
        );
    }
    if mismatched.len() > MAX_LISTED {
        let more = mismatched.len() - MAX_LISTED;
        notes.push(
            format!("ほか {more} 行も列数が合いません"),
            format!("{more} more row(s) also differ in column count"),
        );
    }

    let mut out = callout(lang, &notes.lines);
    out.push_str(&table_md(&body, width));
    Ok(out)
}

/// 取り込みの注記（`> [!NOTE]` の引用）。注記が無ければ空。消しやすい形。
pub(crate) fn callout(lang: Lang, lines: &[String]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out = String::from("> [!NOTE]\n");
    out.push_str(if lang == Lang::Ja { "> **取り込みの注記**\n" } else { "> **Import notes**\n" });
    for l in lines {
        out.push_str("> - ");
        out.push_str(l);
        out.push('\n');
    }
    out.push('\n');
    out
}

/// 先頭の行を見出しにした Markdown の表。`width` 列に満たない行は空欄で埋める。
pub(crate) fn table_md(rows: &[Vec<String>], width: usize) -> String {
    let row_line = |r: &[String]| {
        let mut cells: Vec<&str> = r.iter().map(String::as_str).collect();
        cells.resize(width, "");
        format!("| {} |\n", cells.join(" | "))
    };
    let mut out = String::new();
    out.push_str(&row_line(&rows[0]));
    out.push_str(&format!("|{}\n", " --- |".repeat(width)));
    for r in rows.iter().skip(1) {
        out.push_str(&row_line(r));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sjis(s: &str) -> Vec<u8> {
        let (b, _, _) = encoding_rs::SHIFT_JIS.encode(s);
        b.into_owned()
    }

    #[test]
    fn shift_jis_is_read_not_garbled_and_says_so() {
        let md = to_markdown(&sjis("名前,金額\n田中,1000\n"), false, Lang::Ja).unwrap();
        assert!(md.contains("| 名前 | 金額 |"), "{md}");
        assert!(md.contains("| 田中 | 1000 |"), "{md}");
        assert!(md.contains("Shift-JIS として読みました"), "{md}");
    }

    #[test]
    fn utf8_has_no_note() {
        let md = to_markdown("名前,金額\n田中,1000\n".as_bytes(), false, Lang::Ja).unwrap();
        assert_eq!(md, "| 名前 | 金額 |\n| --- | --- |\n| 田中 | 1000 |\n");
    }

    #[test]
    fn utf8_bom_and_utf16_are_read_without_a_note() {
        let mut b = vec![0xEF, 0xBB, 0xBF];
        b.extend_from_slice("a,b\n1,2\n".as_bytes());
        assert!(!to_markdown(&b, false, Lang::En).unwrap().contains("[!NOTE]"));

        let mut u: Vec<u8> = vec![0xFF, 0xFE];
        for c in "a,b\n1,2\n".encode_utf16() {
            u.extend_from_slice(&c.to_le_bytes());
        }
        let md = to_markdown(&u, false, Lang::En).unwrap();
        assert!(md.starts_with("| a | b |"), "{md}");
        assert!(!md.contains("[!NOTE]"));
    }

    #[test]
    fn tab_delimited_by_extension_and_by_sniffing() {
        let md = to_markdown(b"a\tb\n1\t2\n", true, Lang::En).unwrap();
        assert!(md.starts_with("| a | b |"), "{md}");
        // `.csv` という名前でも、中身がタブ区切りなら読める。
        let md = to_markdown(b"a\tb\n1\t2\n", false, Lang::En).unwrap();
        assert!(md.starts_with("| a | b |"), "{md}");
    }

    #[test]
    fn semicolon_and_quoted_delimiters() {
        let md = to_markdown(b"a;b\n\"1,5\";x\n", false, Lang::En).unwrap();
        assert!(md.contains("| 1,5 | x |"), "{md}");
    }

    #[test]
    fn mismatched_rows_are_noted_and_the_header_stays_the_header() {
        let src = "名前,金額,備考\n田中,1000,東京\n佐藤,2000\n鈴木,3000,名古屋,余分\n";
        let md = to_markdown(src.as_bytes(), false, Lang::Ja).unwrap();
        assert!(md.contains("3 行目: 列数が合いません（2 列・見出しは 3 列）"), "{md}");
        assert!(md.contains("4 行目: 列数が合いません（4 列・見出しは 3 列）"), "{md}");
        // 見出しの上に空の見出し行が付かない（anydoc で起きたこと）。
        let table = md.split("\n\n").last().unwrap();
        assert!(table.starts_with("| 名前 | 備考 |") || table.starts_with("| 名前 | 金額 | 備考 |"), "{md}");
        // 余分な列のデータは落とさない。
        assert!(md.contains("余分"), "{md}");
    }

    #[test]
    fn an_unclosed_quote_is_flagged() {
        let src = "名前,備考\n田中,東京\n高橋,\"福岡\n山田,札幌\n";
        let md = to_markdown(src.as_bytes(), false, Lang::Ja).unwrap();
        assert!(md.contains("3 行目: 引用符が閉じていない可能性があります"), "{md}");
    }

    #[test]
    fn a_closed_multiline_cell_in_a_middle_column_of_the_last_row_is_not_flagged() {
        let src = "名前,住所,金額\n田中,東京,1\n高橋,\"福岡\n市内\",1000\n";
        let md = to_markdown(src.as_bytes(), false, Lang::Ja).unwrap();
        assert!(!md.contains("引用符が閉じていない"), "{md}");
        // 開いたままなら、今までどおり出す。
        let open = "名前,住所,金額\n田中,東京,1\n高橋,\"福岡\n市内,1000\n";
        assert!(to_markdown(open.as_bytes(), false, Lang::Ja).unwrap().contains("引用符が閉じていない"));
    }

    #[test]
    fn the_quote_state_at_the_end_of_a_record() {
        for (raw, open) in [
            ("a,\"b\"", false),
            ("a,\"b\",c", false),
            ("a,\"b\nc\",1000\n", false),
            ("a,\"b\"\"c\"", false),
            ("a,\"b\"\"", true),
            ("a,\"b\nc", true),
            ("5\" pipe,x", false),
            ("\"x", true),
            ("", false),
        ] {
            assert_eq!(ends_inside_quote(raw, b','), open, "{raw:?}");
        }
        assert!(!ends_inside_quote("a\t\"b\tc\"\td", b'\t'));
    }

    #[test]
    fn a_closed_multiline_cell_is_not_flagged() {
        let src = "名前,備考\n田中,\"東京\n都内\"\n";
        let md = to_markdown(src.as_bytes(), false, Lang::Ja).unwrap();
        assert!(!md.contains("引用符"), "{md}");
        assert!(md.contains("東京<br>都内"), "{md}");
    }

    #[test]
    fn pipes_and_newlines_stay_inside_one_cell() {
        let md = to_markdown(b"a,b\n\"x|y\",z\n", false, Lang::En).unwrap();
        assert!(md.contains("| x\\|y | z |"), "{md}");
    }

    #[test]
    fn notes_are_capped() {
        let mut src = String::from("a,b\n");
        for _ in 0..30 {
            src.push_str("1\n");
        }
        let md = to_markdown(src.as_bytes(), false, Lang::En).unwrap();
        assert!(md.contains("10 more row(s)"), "{md}");
        assert_eq!(md.matches("column count differs").count(), 20);
    }

    #[test]
    fn empty_input_is_an_error() {
        assert_eq!(to_markdown(b"", false, Lang::En).unwrap_err(), EMPTY);
        assert_eq!(to_markdown(b"\n\n", false, Lang::En).unwrap_err(), EMPTY);
    }

    #[test]
    fn clipboard_tab_is_a_table_even_with_one_row() {
        let md = from_clipboard("名前\t金額\n田中\t1000", Lang::Ja).unwrap();
        assert_eq!(md, "| 名前 | 金額 |\n| --- | --- |\n| 田中 | 1000 |\n");
        let one = from_clipboard("a\tb", Lang::En).unwrap();
        assert_eq!(one, "| a | b |\n| --- | --- |\n");
    }

    #[test]
    fn clipboard_comma_needs_two_rows_of_the_same_width() {
        assert!(from_clipboard("a,b\n1,2\n", Lang::En).is_ok());
        // 1 行のカンマは文章かもしれない。表にしない。
        assert_eq!(from_clipboard("りんご, みかん, ぶどう", Lang::Ja).unwrap_err(), NOT_A_TABLE);
        assert_eq!(from_clipboard("a,b,c", Lang::En).unwrap_err(), NOT_A_TABLE);
    }

    #[test]
    fn clipboard_prose_and_blank_are_refused() {
        assert_eq!(from_clipboard("これは普通の文章です。\n二行目です。", Lang::Ja).unwrap_err(), NOT_A_TABLE);
        assert_eq!(from_clipboard("  \n ", Lang::Ja).unwrap_err(), EMPTY);
    }

    #[test]
    fn clipboard_excel_cell_with_a_newline_stays_in_its_cell() {
        let md = from_clipboard("a\tb\n\"x\ny\"\tz", Lang::En).unwrap();
        assert!(md.contains("| x<br>y | z |"), "{md}");
    }

    #[test]
    fn clipboard_json_becomes_a_json_table_not_a_garbled_csv() {
        // 整形された JSON（画面で実際に起きた入力）。
        let pretty = "[\n  {\n    \"name\": \"田中\",\n    \"age\": 30\n  },\n  {\n    \"name\": \"佐藤\",\n    \"age\": 25\n  }\n]";
        let md = from_clipboard(pretty, Lang::Ja).unwrap();
        assert_eq!(md, "| name | age |\n| --- | --- |\n| 田中 | 30 |\n| 佐藤 | 25 |\n");
        assert!(!md.contains("列数が合いません"));
    }

    #[test]
    fn clipboard_json_of_a_shape_that_is_no_table_is_refused_not_guessed() {
        assert_eq!(from_clipboard("[[1,2],[3,4]]", Lang::En).unwrap_err(), NOT_A_TABLE);
    }

    #[test]
    fn clipboard_half_of_a_json_is_not_a_table() {
        // 途中から選んだ JSON の断片は、JSON として読めない。カンマ区切りにも見せない。
        let part = "    \"name\": \"田中\",\n    \"age\": 30\n  },\n  {\n    \"name\": \"佐藤\",";
        assert_eq!(from_clipboard(part, Lang::Ja).unwrap_err(), NOT_A_TABLE);
    }

    #[test]
    fn clipboard_a_markdown_link_line_is_not_a_table() {
        assert_eq!(from_clipboard("[リンク](https://example.com), 次の文", Lang::Ja).unwrap_err(), NOT_A_TABLE);
    }

    #[test]
    fn clipboard_two_pasted_json_objects_become_one_table() {
        // 画面で起きた入力: 同じ JSON を 2 回貼って全選択。
        let one = "{\n  \"name\": \"サンプル\",\n  \"n\": 1\n}";
        let md = from_clipboard(&format!("{one}\n\n\n{one}"), Lang::Ja).unwrap();
        assert!(md.contains("2 個の JSON を、1 つの表にまとめました"), "{md}");
        assert!(md.contains("| name | n |"), "{md}");
    }

    #[test]
    fn clipboard_an_existing_markdown_table_is_not_converted_again() {
        let table = "| name | age |\n| --- | --- |\n| 田中 | 30 |\n";
        assert_eq!(from_clipboard(table, Lang::Ja).unwrap_err(), ALREADY_TABLE);
        // 取り込みの注記つき（画面で実際に再変換されたもの）。
        let with_note = format!("> [!NOTE]\n> **取り込みの注記**\n> - 2 個の JSON を…\n\n{table}");
        assert_eq!(from_clipboard(&with_note, Lang::Ja).unwrap_err(), ALREADY_TABLE);
    }

    #[test]
    fn clipboard_a_converted_result_converts_to_nothing_new() {
        // 変換した結果を、そのまま 2 回目に渡しても、表にしない（二重変換の再発防止）。
        let first = from_clipboard("a\tb\n1\t2", Lang::En).unwrap();
        assert_eq!(from_clipboard(&first, Lang::En).unwrap_err(), ALREADY_TABLE);
    }

    #[test]
    fn utf16_big_endian_with_a_bom_is_a_table_without_a_note() {
        let mut b: Vec<u8> = vec![0xFE, 0xFF];
        for c in "名前,金額\n田中,1000\n".encode_utf16() {
            b.extend_from_slice(&c.to_be_bytes());
        }
        let md = to_markdown(&b, false, Lang::Ja).unwrap();
        assert!(md.starts_with("| 名前 | 金額 |"), "{md}");
        assert!(!md.contains("[!NOTE]"), "{md}");
    }

    #[test]
    fn bytes_shift_jis_cannot_read_are_replaced_and_the_note_says_so() {
        // 日本語として読めるファイルに、1 つだけ壊れたバイト（0xFF）が混ざっている。
        let mut b = sjis("名前,金額\n田中太郎");
        b.push(0xFF);
        b.extend_from_slice(b",1000\n");
        let md = to_markdown(&b, false, Lang::Ja).unwrap();
        assert!(md.contains("Shift-JIS として読みました"), "{md}");
        assert!(md.contains("置き換えました"), "{md}");
        assert!(md.contains("田中太郎"), "{md}");
    }

    #[test]
    fn a_western_csv_is_not_garbled_into_japanese() {
        // Windows-1252 の欧文（é・ü）。Shift-JIS で読むと置き換え文字や半角カナになる。
        let b: Vec<u8> = b"nom,prix\ncaf\xE9,3\nth\xE9,4\nm\xFCsli,5\n".to_vec();
        let md = to_markdown(&b, false, Lang::Ja).unwrap();
        assert!(md.contains("café"), "{md}");
        assert!(md.contains("müsli"), "{md}");
        assert!(md.contains("Windows-1252 として読みました"), "{md}");
    }

    #[test]
    fn the_reader_never_errors_on_valid_utf8_with_ragged_rows() {
        // 「読み取りエラーを無視して判定を誤る」への根拠: UTF-8 の文字列を、列数を問わない設定で読むかぎり、
        // csv はエラーを返さない。壊れた入力でも、行は欠けず（飲み込みは別に検出する）、エラーは 0 件。
        for src in ["a,b\n1\n1,2,3\n", "\"x\n\ny", "a\0b,c\n", "\"a\"b,c\n", ",,,\n,,\n", "\r\r\n\n", "\"\"\"\n"] {
            let mut r = ReaderBuilder::new().has_headers(false).flexible(true).delimiter(b',').from_reader(src.as_bytes());
            assert_eq!(r.records().filter(|x| x.is_err()).count(), 0, "{src:?}");
        }
    }

    #[test]
    fn a_quote_opened_mid_file_and_closed_by_a_later_row_is_flagged() {
        // 3 行目で開いた引用符が、5 行目の引用符で閉じる。間の「山田,b」が 1 つのセルに入る。
        let src = "name,note\n田中,ok\n鈴木,\"a\n山田,b\n佐藤,c\"\n高橋,d\n";
        let md = to_markdown(src.as_bytes(), false, Lang::Ja).unwrap();
        assert!(md.contains("3 行目: 引用符が閉じていない可能性があります"), "{md}");
    }

    #[test]
    fn a_big_csv_is_capped_in_rows_and_says_so() {
        let mut src = String::from("n,v\n");
        for i in 0..MAX_ROWS + 5 {
            src.push_str(&format!("{i},x\n"));
        }
        let md = to_markdown(src.as_bytes(), false, Lang::Ja).unwrap();
        assert!(md.contains(&format!("{} 行のうち、先頭の {MAX_ROWS} 行", MAX_ROWS + 5)), "{}", &md[..200]);
        // 見出し + 区切り行 + MAX_ROWS 行
        assert_eq!(md.lines().filter(|l| l.starts_with("| ")).count(), MAX_ROWS + 2);
    }

    #[test]
    fn clipboard_a_csv_whose_last_column_is_empty_is_still_a_table() {
        let md = from_clipboard("名前,メモ\n田中,\n佐藤,\n", Lang::Ja).unwrap();
        assert!(md.starts_with("| 名前 | メモ |"), "{md}");
    }

    #[test]
    fn clipboard_tab_data_inside_quote_marks_is_not_taken_for_a_markdown_table() {
        // 行が `>` で始まるだけで「すでに表」とは言わない（引用の中に貼ったタブ区切りも表にできる）。
        let r = from_clipboard("> 名前\t金額\n> 田中\t1000\n", Lang::Ja);
        assert_ne!(r.as_ref().err().map(String::as_str), Some(ALREADY_TABLE), "{r:?}");
    }

    #[test]
    fn english_notes() {
        let md = to_markdown(&sjis("名前,金額\n田中,1000\n"), false, Lang::En).unwrap();
        assert!(md.contains("Read as Shift-JIS"), "{md}");
        assert!(md.contains("**Import notes**"), "{md}");
    }
}
