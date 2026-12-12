//! Small shared helpers.

pub fn bounded_levenshtein(a: &str, b: &str, max_dist: usize) -> Option<usize> {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len().abs_diff(b.len()) > max_dist {
        return None;
    }
    let max_dist = max_dist.min(a.len().max(b.len()));
    if max_dist == 0 {
        return (a == b).then_some(0);
    }
    if a.is_empty() {
        return Some(b.len());
    }
    if b.is_empty() {
        return Some(a.len());
    }
    let inf = max_dist + 1;
    let mut prev: Vec<usize> = (0..=b.len())
        .map(|j| if j <= max_dist { j } else { inf })
        .collect();
    let mut cur = vec![inf; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        let row = i + 1;
        cur[0] = if row <= max_dist { row } else { inf };
        let j_lo = row.saturating_sub(max_dist).max(1);
        let j_hi = (row + max_dist).min(b.len());
        if j_lo > 1 {
            cur[j_lo - 1] = inf;
        }
        let mut row_min = cur[0];
        for j in j_lo..=j_hi {
            let cost = usize::from(ca != b[j - 1]);
            let v = (prev[j - 1] + cost).min(prev[j] + 1).min(cur[j - 1] + 1);
            cur[j] = v;
            row_min = row_min.min(v);
        }
        if j_hi < b.len() {
            cur[j_hi + 1] = inf;
        }
        if row_min > max_dist {
            return None;
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    (prev[b.len()] <= max_dist).then_some(prev[b.len()])
}

pub fn split_ident_tokens(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            i += 1;
            continue;
        }
        if !cur.is_empty() {
            let prev = chars[i - 1];
            let next = chars.get(i + 1).copied();
            let camel_break = (prev.is_lowercase() && c.is_uppercase())
                || (prev.is_ascii_digit() && c.is_uppercase())
                || (prev.is_uppercase()
                    && c.is_uppercase()
                    && next.is_some_and(char::is_lowercase));
            if camel_break {
                tokens.push(std::mem::take(&mut cur));
            }
        }
        for lc in c.to_lowercase() {
            cur.push(lc);
        }
        i += 1;
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

const ABBREV_GROUPS: &[&[&str]] = &[
    &["addr", "address"],
    &["alloc", "allocate", "allocation"],
    &["arg", "argument"],
    &["attr", "attribute"],
    &[
        "auth",
        "authenticate",
        "authentication",
        "authorize",
        "authorization",
    ],
    &["buf", "buffer"],
    &["cb", "callback"],
    &["cfg", "conf", "config", "configuration"],
    &["chan", "channel"],
    &["char", "character"],
    &["cmd", "command"],
    &["cmp", "compare"],
    &["col", "column"],
    &["conn", "connection"],
    &["ctx", "context"],
    &["cur", "curr", "current"],
    &["db", "database"],
    &["decl", "declaration"],
    &["def", "definition"],
    &["del", "delete"],
    &["dep", "dependency"],
    &["desc", "description"],
    &["dest", "dst", "destination"],
    &["dir", "directory"],
    &["doc", "document", "documentation"],
    &["elem", "element"],
    &["env", "environment"],
    &["err", "error"],
    &["exec", "execute", "execution"],
    &["expr", "expression"],
    &["ext", "extension"],
    &["fmt", "format"],
    &["fn", "func", "function"],
    &["gen", "generate", "generator"],
    &["hdr", "header"],
    &["id", "identifier"],
    &["idx", "index"],
    &["img", "image"],
    &["impl", "implementation"],
    &["info", "information"],
    &["init", "initialize", "initialization"],
    &["iter", "iterator"],
    &["lang", "language"],
    &["len", "length"],
    &["lib", "library"],
    &["loc", "location"],
    &["max", "maximum"],
    &["mem", "memory"],
    &["min", "minimum"],
    &["mod", "module"],
    &["msg", "message"],
    &["num", "number"],
    &["obj", "object"],
    &["op", "operation"],
    &["opt", "option"],
    &["param", "parameter"],
    &["pkg", "package"],
    &["pos", "position"],
    &["prev", "previous"],
    &["proc", "process"],
    &["prop", "property"],
    &["ptr", "pointer"],
    &["ref", "reference"],
    &["reg", "register", "registry"],
    &["repo", "repository"],
    &["req", "request"],
    &["res", "resp", "response"],
    &["ret", "return"],
    &["src", "source"],
    &["srv", "svc", "server", "service"],
    &["stmt", "statement"],
    &["str", "string"],
    &["sym", "symbol"],
    &["sync", "synchronize"],
    &["sys", "system"],
    &["temp", "tmp", "temporary"],
    &["tok", "token"],
    &["tx", "txn", "transaction"],
    &["util", "utils", "utility", "utilities"],
    &["val", "value"],
    &["var", "variable"],
    &["ver", "version"],
    &["ws", "workspace"],
];

fn abbrev_group_id(token: &str) -> Option<usize> {
    let find = |w: &str| {
        ABBREV_GROUPS
            .iter()
            .position(|group| group.iter().any(|g| g.eq_ignore_ascii_case(w)))
    };
    if let Some(id) = find(token) {
        return Some(id);
    }
    if token.len() >= 4
        && let Some(sing) = token.strip_suffix('s')
    {
        return find(sing);
    }
    None
}

pub fn abbrev_equivalent(a: &str, b: &str) -> bool {
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    matches!((abbrev_group_id(a), abbrev_group_id(b)), (Some(x), Some(y)) if x == y)
}

pub fn abbrev_expansions(token: &str) -> &'static [&'static str] {
    abbrev_group_id(token).map_or(&[], |id| ABBREV_GROUPS[id])
}

pub fn ident_token_similarity(query: &[String], cand: &[String]) -> Option<i64> {
    if query.is_empty() || cand.is_empty() {
        return None;
    }
    if query == cand {
        return Some(550);
    }
    if query.len() == cand.len() && query.iter().zip(cand).all(|(a, b)| abbrev_equivalent(a, b)) {
        return Some(500);
    }
    let mut used = vec![false; cand.len()];
    let mut matched = 0usize;
    for qt in query {
        if let Some(pos) = cand
            .iter()
            .enumerate()
            .position(|(j, ct)| !used[j] && abbrev_equivalent(qt, ct))
        {
            used[pos] = true;
            matched += 1;
        }
    }
    if matched == 0 {
        return None;
    }
    if matched == query.len()
        && (query.len() >= 2 || query[0].len() >= 3 || abbrev_group_id(&query[0]).is_some())
    {
        let extra = cand.len().saturating_sub(query.len()) as i64;
        return Some((340 - 25 * extra).max(200));
    }
    if matched == cand.len()
        && (cand.len() >= 2 || cand[0].len() >= 3 || abbrev_group_id(&cand[0]).is_some())
    {
        let extra = query.len().saturating_sub(cand.len()) as i64;
        return Some((300 - 25 * extra).max(180));
    }
    if query.len() >= 2 && matched * 2 >= query.len().max(cand.len()) {
        return Some(180 + 20 * matched as i64);
    }
    None
}

pub fn normalize_query_spelling(query: &str) -> String {
    let mut s = query.trim();
    s = s.strip_suffix("()").unwrap_or(s);
    if let Some((head, tail)) = s.rsplit_once('/')
        && !head.is_empty()
        && !tail.is_empty()
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        s = head;
    }
    while let Some(rest) = s
        .strip_prefix("crate::")
        .or_else(|| s.strip_prefix("self::"))
        .or_else(|| s.strip_prefix("super::"))
        .or_else(|| s.strip_prefix("::"))
    {
        s = rest;
    }
    if !s.contains("::")
        && !s.starts_with(':')
        && !s.ends_with(':')
        && s.bytes().filter(|&b| b == b':').count() == 1
    {
        return s.replacen(':', ".", 1);
    }
    s.to_string()
}

/// Byte-wise Levenshtein distance with an early exit for very different lengths.
pub fn levenshtein(a: &str, b: &str) -> usize {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len().abs_diff(b.len()) > 8 {
        return usize::MAX / 2;
    }
    if a.is_empty() {
        return b.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

pub fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else if word.ends_with("ch") || word.ends_with('s') || word.ends_with('x') {
        format!("{} {word}es", thousands(n))
    } else {
        format!("{} {word}s", thousands(n))
    }
}

/// Etags are the full 64-bit xxh3 hash of a file's content, printed as 16
/// hex digits (the width is fixed so a trailing `@word` in a filename is
/// never mistaken for one).
pub fn is_etag(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn parse_etag(s: &str) -> Option<u64> {
    if is_etag(s) {
        u64::from_str_radix(s, 16).ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(levenshtein("kitten", "sitting"), 3);
        assert_eq!(levenshtein("", "abc"), 3);
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(thousands(12), "12");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KB");
        assert_eq!(plural(1, "file"), "1 file");
        assert_eq!(plural(3, "file"), "3 files");
        assert_eq!(plural(2, "match"), "2 matches");
        assert_eq!(parse_etag("000000000000abcd"), Some(0xabcd));
        assert_eq!(parse_etag("ffffffffffffffff"), Some(u64::MAX));
        assert_eq!(parse_etag("0000abcd"), None);
        assert_eq!(parse_etag("xyz"), None);
    }

    #[test]
    fn ident_tokens_abbrevs_normalization_and_bounded_levenshtein() {
        assert_eq!(split_ident_tokens("XMLParser"), vec!["xml", "parser"]);
        assert_eq!(split_ident_tokens("parseCfg"), vec!["parse", "cfg"]);
        assert_eq!(split_ident_tokens("get_context"), vec!["get", "context"]);
        assert_eq!(split_ident_tokens("parse-cfg"), vec!["parse", "cfg"]);
        assert_eq!(
            split_ident_tokens("getHTTPResponse"),
            vec!["get", "http", "response"]
        );
        assert_eq!(split_ident_tokens("HTTP2Server"), vec!["http2", "server"]);

        assert!(abbrev_equivalent("cfg", "config"));
        assert!(abbrev_equivalent("cfg", "configuration"));
        assert!(abbrev_equivalent("ctx", "context"));
        assert!(abbrev_equivalent("resp", "response"));
        assert!(abbrev_equivalent("tx", "transaction"));
        assert!(abbrev_equivalent("svc", "service"));
        assert!(!abbrev_equivalent("cfg", "context"));

        assert_eq!(
            ident_token_similarity(
                &split_ident_tokens("XMLParser"),
                &split_ident_tokens("xml_parser")
            ),
            Some(550)
        );
        assert_eq!(
            ident_token_similarity(
                &split_ident_tokens("parseCfg"),
                &split_ident_tokens("parseConfiguration")
            ),
            Some(500)
        );
        assert_eq!(
            ident_token_similarity(
                &split_ident_tokens("getCtx"),
                &split_ident_tokens("get_context")
            ),
            Some(500)
        );

        assert_eq!(normalize_query_spelling("crate::foo::Bar"), "foo::Bar");
        assert_eq!(
            normalize_query_spelling("super::self::mod_a::fn_b()"),
            "mod_a::fn_b"
        );
        assert_eq!(normalize_query_spelling("mod:fn/2"), "mod.fn");
        assert_eq!(normalize_query_spelling("Enum.map/2"), "Enum.map");
        assert_eq!(
            normalize_query_spelling("initWithFrame:style:"),
            "initWithFrame:style:"
        );

        for (a, b) in [
            ("kitten", "sitting"),
            ("", "abc"),
            ("abc", ""),
            ("abc", "abc"),
            ("config", "cnfg"),
            ("abcdef", "azced"),
            ("short", "muchlongerstring"),
        ] {
            let exact = levenshtein(a, b);
            for max_d in 0..=6 {
                let got = bounded_levenshtein(a, b, max_d);
                if exact <= max_d {
                    assert_eq!(got, Some(exact), "{a} vs {b} max_d={max_d}");
                } else {
                    assert_eq!(got, None, "{a} vs {b} max_d={max_d}");
                }
            }
        }
        assert_eq!(
            bounded_levenshtein("kitten", "sitting", usize::MAX),
            Some(3)
        );
        assert_eq!(bounded_levenshtein("", "", usize::MAX), Some(0));
    }
}
