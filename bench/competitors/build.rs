// Generates the 200-field row structs of the wide workloads (one per row-based client) into
// OUT_DIR/wide.rs. Column k is c{k}, of kind KINDS[k % 5], as in src/workload.rs.

use std::fmt::Write;

const COLUMNS: usize = 200;
const KINDS: [&str; 5] = ["u64", "f64", "str", "nstr", "lcstr"];

fn main() {
    let mut o = String::new();
    let cols: Vec<(usize, &str)> = (0..COLUMNS).map(|k| (k, KINDS[k % KINDS.len()])).collect();

    // Borrowed select rows (official, chconn).
    for (name, derive) in [("OfficialWideRef", "clickhouse::Row"), ("ChconnWideRef", "chconn::Row")] {
        write!(o, "#[derive({derive}, serde::Deserialize)]\npub struct {name}<'a> {{\n").unwrap();
        for &(k, kind) in &cols {
            let ty = match kind {
                "u64" => "u64",
                "f64" => "f64",
                "nstr" => "Option<&'a str>",
                _ => "&'a str",
            };
            let borrow = if kind == "nstr" { "#[serde(borrow)] " } else { "" };
            writeln!(o, "    {borrow}pub c{k}: {ty},").unwrap();
        }
        write!(o, "}}\n\nimpl {name}<'_> {{\n    pub fn fold(&self, s: &mut Sum) {{\n").unwrap();
        for &(k, kind) in &cols {
            writeln!(o, "        {}", fold_stmt(k, kind, "")).unwrap();
        }
        o.push_str("        s.rows += 1;\n    }\n}\n\n");
    }

    // Owned reusable insert rows: official (clickhouse) and chconn.
    for (name, derive) in [("OfficialWide", "clickhouse::Row"), ("ChconnWide", "chconn::Row")] {
        write!(o, "#[derive({derive}, serde::Serialize, Default)]\npub struct {name} {{\n").unwrap();
        for &(k, kind) in &cols {
            writeln!(o, "    pub c{k}: {},", owned_ty(kind)).unwrap();
        }
        write!(o, "}}\n\nimpl {name} {{\n    /// Overwrites this row with row `i`, reusing its string buffers.\n")
            .unwrap();
        o.push_str("    pub fn fill(&mut self, i: u64, s: &mut Sum) {\n");
        for &(k, kind) in &cols {
            let v = format!("i + {k}");
            let stmt = match kind {
                "u64" => format!("self.c{k} = {v};"),
                "f64" => format!("self.c{k} = ({v}) as f64 / 4.0;"),
                "str" => format!("text_into(&mut self.c{k}, {v});"),
                "lcstr" => format!("text_into(&mut self.c{k}, ({v}) % 100);"),
                "nstr" => format!(
                    "self.c{k} = if ({v}) % 10 == 0 {{ None }} else {{ \
                     let mut b = self.c{k}.take().unwrap_or_default(); text_into(&mut b, {v}); Some(b) }};"
                ),
                _ => unreachable!(),
            };
            writeln!(o, "        {stmt}").unwrap();
            writeln!(o, "        {}", fold_stmt(k, kind, "&")).unwrap();
        }
        o.push_str("        s.rows += 1;\n    }\n}\n\n");
    }

    // klickhouse: owned row for both directions.
    o.push_str("#[derive(klickhouse::Row)]\npub struct KlickWide {\n");
    for &(k, kind) in &cols {
        writeln!(o, "    pub c{k}: {},", owned_ty(kind)).unwrap();
    }
    o.push_str("}\n\nimpl KlickWide {\n    pub fn fold(&self, s: &mut Sum) {\n");
    for &(k, kind) in &cols {
        writeln!(o, "        {}", fold_stmt(k, kind, "&")).unwrap();
    }
    o.push_str("        s.rows += 1;\n    }\n\n    pub fn make(i: u64) -> Self {\n        Self {\n");
    for &(k, kind) in &cols {
        let v = format!("i + {k}");
        let e = match kind {
            "u64" => v,
            "f64" => format!("({v}) as f64 / 4.0"),
            "str" => format!("text({v})"),
            "lcstr" => format!("text(({v}) % 100)"),
            "nstr" => format!("if ({v}) % 10 == 0 {{ None }} else {{ Some(text({v})) }}"),
            _ => unreachable!(),
        };
        writeln!(o, "            c{k}: {e},").unwrap();
    }
    o.push_str("        }\n    }\n}\n");

    let out = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("wide.rs");
    std::fs::write(out, o).unwrap();
    println!("cargo::rerun-if-changed=build.rs");
}

fn owned_ty(kind: &str) -> &'static str {
    match kind {
        "u64" => "u64",
        "f64" => "f64",
        "nstr" => "Option<String>",
        _ => "String",
    }
}

/// The checksum statement for field c{k}; `r` is "&" when the field is an owned String.
fn fold_stmt(k: usize, kind: &str, r: &str) -> String {
    match kind {
        "u64" => format!("s.u += self.c{k};"),
        "f64" => format!("s.f += self.c{k};"),
        "nstr" => format!("s.nstr(self.c{k}.as_deref());"),
        _ => format!("s.str({r}self.c{k});"),
    }
}
