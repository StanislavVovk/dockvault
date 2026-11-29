use std::collections::HashSet;

pub(crate) fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned.chars().all(|c| c == '.') {
        format!("_{cleaned}")
    } else {
        cleaned
    }
}

pub(crate) fn unique_name(base: &str, ext: &str, used: &mut HashSet<String>) -> String {
    let mut candidate = format!("{base}{ext}");
    let mut n = 2;
    while used.contains(&candidate) {
        candidate = format!("{base}-{n}{ext}");
        n += 1;
    }
    used.insert(candidate.clone());
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_replaces_unsafe_chars() {
        assert_eq!(sanitize("shop/db name"), "shop_db_name");
        assert_eq!(sanitize("app-db_1.x"), "app-db_1.x");
        assert_eq!(sanitize("база"), "____");
        assert_eq!(sanitize(""), "_");
        assert_eq!(sanitize(".."), "_..");
    }

    #[test]
    fn unique_name_adds_suffix_on_collision() {
        let mut used = HashSet::new();
        assert_eq!(unique_name("a_b", ".dump", &mut used), "a_b.dump");
        assert_eq!(unique_name("a_b", ".dump", &mut used), "a_b-2.dump");
        assert_eq!(unique_name("a_b", ".dump", &mut used), "a_b-3.dump");
        assert_eq!(unique_name("c", "", &mut used), "c");
    }
}
