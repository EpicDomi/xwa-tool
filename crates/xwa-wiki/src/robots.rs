//! `robots.txt` (RFC 9309): whether a site lets programs like this one at
//! a path, and how long it asks them to wait between requests.

use std::time::Duration;

#[derive(Debug, Default, PartialEq)]
pub struct Rules {
    /// (allowed, path pattern)
    rules: Vec<(bool, String)>,
    pub delay: Option<Duration>,
}

/// The rules for `agent` (a name, in lower case): those of the groups that
/// name it, or else those for everyone.
pub fn parse(text: &str, agent: &str) -> Rules {
    let mut ours = Rules::default();
    let mut everyones = Rules::default();
    let mut named = false;
    // Which of the two the current group is for.
    let mut group = (false, false);
    let mut in_agents = false;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
        if key == "user-agent" {
            if !in_agents {
                group = (false, false);
                in_agents = true;
            }
            group.0 |= value.eq_ignore_ascii_case(agent);
            group.1 |= value == "*";
            named |= group.0;
            continue;
        }
        in_agents = false;
        for (applies, rules) in [(group.0, &mut ours), (group.1, &mut everyones)] {
            if !applies {
                continue;
            }
            match key.as_str() {
                "allow" | "disallow" if !value.is_empty() => {
                    rules.rules.push((key == "allow", value.to_string()));
                }
                "crawl-delay" => {
                    rules.delay = value
                        .parse::<f64>()
                        .ok()
                        .filter(|d| (0.0..=3600.0).contains(d))
                        .map(Duration::from_secs_f64);
                }
                _ => {}
            }
        }
    }
    if named { ours } else { everyones }
}

impl Rules {
    /// Whether `path` may be asked for: the longest rule that matches it
    /// decides, and allowing wins a tie.
    pub fn allows(&self, path: &str) -> bool {
        self.rules
            .iter()
            .filter(|(_, p)| matches(p, path))
            .max_by_key(|(allow, p)| (p.len(), *allow))
            .is_none_or(|(allow, _)| *allow)
    }
}

/// Whether `path` starts with `pattern`, in which `*` stands for anything
/// and a final `$` for the end.
fn matches(pattern: &str, path: &str) -> bool {
    let (pattern, whole) = match pattern.strip_suffix('$') {
        Some(p) => (p, true),
        None => (pattern, false),
    };
    let mut parts = pattern.split('*');
    let Some(mut rest) = path.strip_prefix(parts.next().unwrap_or("")) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    for (i, part) in parts.iter().enumerate() {
        if whole && i + 1 == parts.len() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    !whole || rest.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_longest_rule_decides() {
        let r = parse(
            "User-agent: *\nDisallow: /w/ # scripts\nAllow: /w/load.php\nCrawl-delay: 10\n\n\
             User-agent: Bad\nUser-agent: Worse\nDisallow: /\n",
            "xwa-tool",
        );
        assert!(!r.allows("/w/api.php"));
        assert!(r.allows("/w/load.php"));
        assert!(r.allows("/wiki/Dune"));
        assert_eq!(r.delay, Some(Duration::from_secs(10)));
        assert!(!parse("User-agent: Bad\nUser-agent: Worse\nDisallow: /", "worse").allows("/x"));
    }

    #[test]
    fn a_group_that_names_us_replaces_everyones() {
        let text = "User-agent: *\nDisallow: /\n\nUser-agent: xwa-tool\nDisallow: /private\n";
        let r = parse(text, "xwa-tool");
        assert!(r.allows("/api.php"));
        assert!(!r.allows("/private/x"));
        assert!(!parse(text, "other").allows("/api.php"));
        assert!(parse("", "xwa-tool").allows("/api.php"));
        assert!(parse("User-agent: *\nDisallow:\n", "x").allows("/api.php"));
    }

    #[test]
    fn stars_and_ends() {
        assert!(matches("/*.php$", "/w/api.php"));
        assert!(!matches("/*.php$", "/w/api.php?x"));
        assert!(matches("/*action=", "/index.php?title=A&action=raw"));
        assert!(matches("/w/$", "/w/"));
        assert!(!matches("/w/$", "/w/api.php"));
    }
}
