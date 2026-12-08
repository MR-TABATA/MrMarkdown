//! JSON を Markdown の表にして *読む* ための変換（CSV・TSV と同じ入口。`tabular.rs`）。
//!
//! **形が決まっているものだけ表にする**（読めない形に開くと、信頼を失うため）:
//! - オブジェクトの配列 → 表。列はキーの和集合を**ファイルに書かれた順**に並べる。無いキーは空欄。
//! - 単一のオブジェクト → 「キー｜値」の 2 列の表。
//! - 値だけの配列 → 1 列の表。
//! - それ以外（数値だけ・配列の配列・オブジェクトと値の混在など）→ 表にしない（`NOT_A_TABLE`）。
//!
//! **最上位の値が複数あるとき**（`{...}{...}` や 1 行ずつの JSON Lines）も読む。全部がオブジェクトなら
//! 1 つの表にまとめ、種類が混ざっていれば値ごとに別の表にして上から並べる（注記で知らせる）。
//!
//! 値が入れ子（オブジェクト・配列）のときは、**展開せず、JSON のまま 1 つのセルに入れる**
//! （注記で知らせる）。大きなファイルは先頭の `MAX_ROWS` 行まで（注記で知らせる）。

use crate::tabular::{callout, cell, decode, table_md, Encoding, Lang, EMPTY};
use serde_json::Value;

/// 表にできない形のときの理由。`tabular::NOT_A_TABLE` と同じ値にする。
pub const NOT_A_TABLE: &str = crate::tabular::NOT_A_TABLE;

/// 表に出す行数の上限。これを超えたら先頭だけにして注記する（巨大な表で画面が固まらないように）。
const MAX_ROWS: usize = crate::tabular::MAX_ROWS;

/// 表に出す列数の上限。キーが全部別名のような JSON は、列が何千にも膨らみ、表が巨大になる。
const MAX_COLUMNS: usize = 200;

fn scalar(v: &Value, nested: &mut bool) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => cell(s),
        Value::Array(_) | Value::Object(_) => {
            *nested = true;
            cell(&serde_json::to_string(v).unwrap_or_default())
        }
    }
}

pub fn to_markdown(bytes: &[u8], lang: Lang) -> Result<String, String> {
    let (text, encoding) = decode(bytes);
    // JSON は UTF-8（BOM・UTF-16 も可）。それ以外で読めたものは、JSON ではない。
    if matches!(encoding, Encoding::ShiftJis { .. }) {
        return Err(if lang == Lang::Ja {
            "JSON として読めません（UTF-8 ではありません）".to_string()
        } else {
            "Not valid JSON (the file is not UTF-8)".to_string()
        });
    }
    from_text(&text, lang)
}

fn invalid(e: &serde_json::Error, lang: Lang) -> String {
    if lang == Lang::Ja {
        format!("JSON として読めません（{} 行目・{} 桁目: {}）", e.line(), e.column(), e)
    } else {
        format!("Not valid JSON (line {}, column {}: {})", e.line(), e.column(), e)
    }
}

/// すでに文字列になっている JSON（貼り付け）を表にする。読めなければ理由つきの `Err`。
/// 最上位の値が複数あっても読む（JSON として正しいのは 1 つだけだが、続けて貼る・JSON Lines は普通にある）。
pub fn from_text(text: &str, lang: Lang) -> Result<String, String> {
    let mut values: Vec<Value> = Vec::new();
    let mut cut_short = false; // 最上位の値が上限を超えた（続きは読んでいない）
    for item in serde_json::Deserializer::from_str(text).into_iter::<Value>() {
        match item {
            Ok(v) => values.push(v),
            Err(e) => return Err(invalid(&e, lang)),
        }
        // 1 行 1 個の JSON Lines が大量にあっても、表に出す分だけ読んで止める。
        if values.len() > MAX_ROWS {
            cut_short = true;
            break;
        }
    }
    if values.len() <= 1 {
        return match values.first() {
            Some(v) => build(v, lang),
            None => Err(EMPTY.to_string()),
        };
    }

    let n = values.len();
    // 全部がオブジェクト: 1 件 1 行の 1 つの表にまとめる（JSON Lines と同じ読み方）。
    if values.iter().all(Value::is_object) {
        let (rows, mut notes) = parts(&Value::Array(values), lang)?;
        notes.insert(
            0,
            if lang == Lang::Ja {
                format!("{n} 個の JSON を、1 つの表にまとめました（1 個が 1 行）")
            } else {
                format!("Combined {n} JSON values into one table (one row each)")
            },
        );
        if cut_short {
            notes.push(if lang == Lang::Ja {
                format!("先頭の {MAX_ROWS} 個までを読み、続きは読んでいません")
            } else {
                format!("Read only the first {MAX_ROWS} values; the rest was not read")
            });
        }
        return Ok(callout(lang, &notes) + &table_md(&rows, rows[0].len().max(1)));
    }
    // 種類が混ざっている: 値ごとに別の表にして、上から並べる。
    let mut notes: Vec<String> = vec![if lang == Lang::Ja {
        format!("{n} 個の JSON を、それぞれ別の表にしました")
    } else {
        format!("Made {n} JSON values into separate tables")
    }];
    let mut tables: Vec<String> = Vec::new();
    for v in &values {
        let (rows, ns) = parts(v, lang)?;
        for note in ns {
            if !notes.contains(&note) {
                notes.push(note);
            }
        }
        tables.push(table_md(&rows, rows[0].len().max(1)));
    }
    Ok(callout(lang, &notes) + &tables.join("\n"))
}

fn build(value: &Value, lang: Lang) -> Result<String, String> {
    let (rows, notes) = parts(value, lang)?;
    Ok(callout(lang, &notes) + &table_md(&rows, rows[0].len().max(1)))
}

/// 1 つの値を、表の行（先頭が見出し）と注記にする。
fn parts(value: &Value, lang: Lang) -> Result<(Vec<Vec<String>>, Vec<String>), String> {
    let mut nested = false;
    let mut truncated: Option<usize> = None;
    let mut columns_cut: Option<usize> = None;
    let rows: Vec<Vec<String>> = match value {
        Value::Array(items) if items.is_empty() => return Err(EMPTY.to_string()),
        Value::Array(items) if items.iter().all(Value::is_object) => {
            // 列は、キーの和集合を出現順に（preserve_order で、ファイルの順が保たれる）。
            // **表に出す件数の分だけ**から集める（出さない分まで調べない）。調べ済みのキーは集合で
            // 引く（列一覧を端から探し直すと、キーが多いとき件数 × 列数の比較になる）。
            let mut columns: Vec<&str> = Vec::new();
            let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for it in items.iter().take(MAX_ROWS) {
                for k in it.as_object().unwrap().keys() {
                    if seen.insert(k.as_str()) {
                        columns.push(k);
                    }
                }
            }
            let all_columns = columns.len();
            columns.truncate(MAX_COLUMNS);
            if all_columns > MAX_COLUMNS {
                columns_cut = Some(all_columns);
            }
            if columns.is_empty() {
                return Err(EMPTY.to_string()); // `[{}, {}]` は、表にする中身が無い
            }
            let mut rows = vec![columns.iter().map(|k| cell(k)).collect::<Vec<_>>()];
            if items.len() > MAX_ROWS {
                truncated = Some(items.len());
            }
            for it in items.iter().take(MAX_ROWS) {
                let obj = it.as_object().unwrap();
                rows.push(
                    columns
                        .iter()
                        .map(|k| obj.get(*k).map(|v| scalar(v, &mut nested)).unwrap_or_default())
                        .collect(),
                );
            }
            rows
        }
        Value::Array(items) if items.iter().all(|v| !v.is_object() && !v.is_array()) => {
            let head = if lang == Lang::Ja { "値" } else { "value" };
            let mut rows = vec![vec![head.to_string()]];
            if items.len() > MAX_ROWS {
                truncated = Some(items.len());
            }
            for it in items.iter().take(MAX_ROWS) {
                rows.push(vec![scalar(it, &mut nested)]);
            }
            rows
        }
        Value::Object(map) => {
            if map.is_empty() {
                return Err(EMPTY.to_string());
            }
            let (k, v) = if lang == Lang::Ja { ("キー", "値") } else { ("key", "value") };
            let mut rows = vec![vec![k.to_string(), v.to_string()]];
            if map.len() > MAX_ROWS {
                truncated = Some(map.len());
            }
            for (key, val) in map.iter().take(MAX_ROWS) {
                rows.push(vec![cell(key), scalar(val, &mut nested)]);
            }
            rows
        }
        _ => return Err(NOT_A_TABLE.to_string()),
    };

    let mut notes: Vec<String> = Vec::new();
    if nested {
        notes.push(if lang == Lang::Ja {
            "入れ子の値（オブジェクト・配列）は、展開せず JSON のまま 1 つのセルに入れました".to_string()
        } else {
            "Nested values (objects and arrays) are kept as JSON inside one cell, not expanded".to_string()
        });
    }
    if let Some(all) = columns_cut {
        notes.push(if lang == Lang::Ja {
            format!("{all} 列のうち、先頭の {MAX_COLUMNS} 列だけを表にしました")
        } else {
            format!("Showing the first {MAX_COLUMNS} of {all} columns")
        });
    }
    if let Some(total) = truncated {
        notes.push(if lang == Lang::Ja {
            format!("{total} 件のうち、先頭の {MAX_ROWS} 件だけを表にしました")
        } else {
            format!("Showing the first {MAX_ROWS} of {total} items")
        });
    }
    Ok((rows, notes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn md(src: &str) -> Result<String, String> {
        to_markdown(src.as_bytes(), Lang::Ja)
    }

    #[test]
    fn an_array_of_objects_is_a_table_in_file_order() {
        // キーは五十音・ABC 順ではなく、ファイルに書かれた順（"name" が "age" より先）。
        let out = md(r#"[{"name":"田中","age":30},{"name":"佐藤","age":25}]"#).unwrap();
        assert_eq!(out, "| name | age |\n| --- | --- |\n| 田中 | 30 |\n| 佐藤 | 25 |\n");
    }

    #[test]
    fn keys_missing_from_some_objects_become_empty_cells_and_extra_keys_add_columns() {
        let out = md(r#"[{"a":1},{"a":2,"b":3},{"c":4}]"#).unwrap();
        assert_eq!(out, "| a | b | c |\n| --- | --- | --- |\n| 1 |  |  |\n| 2 | 3 |  |\n|  |  | 4 |\n");
    }

    #[test]
    fn scalars_render_plainly_and_null_is_empty() {
        let out = md(r#"[{"a":true,"b":null,"c":1.5,"d":"x|y"}]"#).unwrap();
        assert!(out.contains("| true |  | 1.5 | x\\|y |"), "{out}");
    }

    #[test]
    fn nested_values_stay_as_json_in_one_cell_and_are_noted() {
        let out = md(r#"[{"a":{"b":1},"c":[1,2]}]"#).unwrap();
        assert!(out.contains("| {\"b\":1} | [1,2] |"), "{out}");
        assert!(out.contains("入れ子の値"), "{out}");
        // 入れ子が無ければ、注記は出ない。
        assert!(!md(r#"[{"a":1}]"#).unwrap().contains("[!NOTE]"));
    }

    #[test]
    fn a_single_object_is_a_key_value_table() {
        let out = md(r#"{"name":"田中","tags":["a","b"]}"#).unwrap();
        assert!(out.contains("| キー | 値 |"), "{out}");
        assert!(out.contains("| name | 田中 |"), "{out}");
        assert!(out.contains("| tags | [\"a\",\"b\"] |"), "{out}");
    }

    #[test]
    fn an_array_of_plain_values_is_one_column() {
        let out = to_markdown(b"[1, \"two\", true]", Lang::En).unwrap();
        assert_eq!(out, "| value |\n| --- |\n| 1 |\n| two |\n| true |\n");
    }

    #[test]
    fn shapes_that_are_not_a_table_are_refused() {
        assert_eq!(md("42").unwrap_err(), NOT_A_TABLE);
        assert_eq!(md("\"text\"").unwrap_err(), NOT_A_TABLE);
        assert_eq!(md("[[1,2],[3,4]]").unwrap_err(), NOT_A_TABLE); // 配列の配列
        assert_eq!(md(r#"[{"a":1}, 2]"#).unwrap_err(), NOT_A_TABLE); // 混在
    }

    #[test]
    fn empty_containers_are_empty_not_a_blank_page() {
        assert_eq!(md("[]").unwrap_err(), EMPTY);
        assert_eq!(md("{}").unwrap_err(), EMPTY);
    }

    #[test]
    fn invalid_json_says_where() {
        let e = md("[{\"a\":1},\n {\"b\":}]").unwrap_err();
        assert!(e.contains("JSON として読めません"), "{e}");
        assert!(e.contains("2 行目"), "{e}");
    }

    #[test]
    fn a_utf8_bom_is_accepted_and_shift_jis_is_not_json() {
        let mut b = vec![0xEF, 0xBB, 0xBF];
        b.extend_from_slice(br#"[{"a":1}]"#);
        assert!(to_markdown(&b, Lang::En).is_ok());
        let (sj, _, _) = encoding_rs::SHIFT_JIS.encode("[{\"名前\":\"田中\"}]");
        assert!(to_markdown(&sj, Lang::En).unwrap_err().contains("not UTF-8"));
    }

    #[test]
    fn a_huge_array_is_capped_and_says_so() {
        let items: Vec<String> = (0..MAX_ROWS + 5).map(|i| format!("{{\"n\":{i}}}")).collect();
        let out = md(&format!("[{}]", items.join(","))).unwrap();
        assert!(out.contains(&format!("{} 件のうち、先頭の {MAX_ROWS} 件", MAX_ROWS + 5)), "{}", &out[..200]);
        // 見出し + 区切り行 + MAX_ROWS 行
        assert_eq!(out.lines().filter(|l| l.starts_with("| ")).count(), MAX_ROWS + 2);
    }

    #[test]
    fn several_objects_in_a_row_become_one_table() {
        // 画面で起きた入力: 同じ形のオブジェクトを続けて貼る（空行をはさむ）。
        let out = md("{\"a\":1,\"b\":\"x\"}\n\n\n{\"a\":2,\"b\":\"y\"}").unwrap();
        assert!(out.contains("2 個の JSON を、1 つの表にまとめました"), "{out}");
        assert!(out.ends_with("| a | b |\n| --- | --- |\n| 1 | x |\n| 2 | y |\n"), "{out}");
        // 区切りが無くても、JSON Lines（1 行 1 個）でも同じ。
        assert!(md("{\"a\":1}{\"a\":2}").unwrap().contains("| 1 |\n| 2 |"));
        assert!(md("{\"a\":1}\n{\"a\":2}\n").unwrap().contains("| 1 |\n| 2 |"));
    }

    #[test]
    fn mixed_kinds_become_separate_tables_in_order() {
        let out = md("[{\"n\":1},{\"n\":2}]\n{\"k\":\"v\"}").unwrap();
        assert!(out.contains("2 個の JSON を、それぞれ別の表にしました"), "{out}");
        let first = out.find("| n |").unwrap();
        let second = out.find("| キー | 値 |").unwrap();
        assert!(first < second, "{out}");
        assert!(out.contains("| 2 |\n\n| キー | 値 |"), "{out}"); // 表のあいだは空行 1 つ
    }

    #[test]
    fn several_values_that_are_not_tables_are_refused_whole() {
        assert_eq!(md("{\"a\":1} 42").unwrap_err(), NOT_A_TABLE);
    }

    #[test]
    fn a_broken_second_value_still_says_where() {
        let e = md("{\"a\":1}\n{\"b\":}").unwrap_err();
        assert!(e.contains("2 行目"), "{e}");
    }

    #[test]
    fn objects_with_no_keys_have_nothing_to_show() {
        assert_eq!(md("[{}, {}]").unwrap_err(), EMPTY);
    }

    #[test]
    fn thousands_of_distinct_keys_are_capped_in_columns_and_stay_fast() {
        // キーが全部別名: 以前は件数 × 列数の比較になり、列が何千にも膨らんだ。
        let items: Vec<String> = (0..3000).map(|i| format!("{{\"k{i}\":{i}}}")).collect();
        let t = std::time::Instant::now();
        let out = md(&format!("[{}]", items.join(","))).unwrap();
        assert!(out.contains(&format!("3000 列のうち、先頭の {MAX_COLUMNS} 列")), "{}", &out[..200]);
        assert!(t.elapsed().as_secs() < 5, "遅すぎる: {:?}", t.elapsed());
        let header = out.lines().find(|l| l.starts_with("| k0 ")).unwrap();
        assert_eq!(header.matches(" | ").count() + 1, MAX_COLUMNS);
    }

    #[test]
    fn a_flood_of_top_level_values_is_read_only_up_to_the_cap() {
        let items: Vec<String> = (0..MAX_ROWS + 50).map(|i| format!("{{\"n\":{i}}}")).collect();
        let out = md(&items.join("\n")).unwrap();
        assert!(out.contains("続きは読んでいません"), "{}", &out[..300]);
    }

    #[test]
    fn english_headers_and_notes() {
        let out = to_markdown(br#"{"a":{"b":1}}"#, Lang::En).unwrap();
        assert!(out.contains("| key | value |"), "{out}");
        assert!(out.contains("Nested values"), "{out}");
    }
}
