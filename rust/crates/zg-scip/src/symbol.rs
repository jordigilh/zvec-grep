//! The scip-java v0.14.2 symbol scheme
//! (`scip-java maven <package-name> <version> <symbol>`, `local <id>`,
//! `jdk <major>` packages, `.` placeholders) and the constructor-union rule
//! (DD `symbol.rs`).

/// A parsed scip-java symbol string.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedSymbol {
    /// The full symbol string as it appears in the index.
    pub full: String,
    /// `scheme manager package-name version` head; empty for locals.
    pub scheme: String,
    pub manager: String,
    pub package_name: String,
    pub version: String,
    /// The descriptor tail (everything after the head), or the local id.
    pub normalized: String,
    pub is_local: bool,
}

impl ParsedSymbol {
    /// Parses a symbol string. The head split assumes scip-java v0.14.2
    /// emits no escaped spaces in `scheme`/`manager`/`package-name`/
    /// `version` (Maven coordinates, `jdk`, `.` and versions cannot contain
    /// spaces in its output); the descriptor tail is kept verbatim.
    #[must_use]
    pub fn parse(symbol: &str) -> Self {
        if let Some(local_id) = symbol.strip_prefix("local ") {
            return Self {
                full: symbol.to_owned(),
                scheme: String::new(),
                manager: String::new(),
                package_name: String::new(),
                version: String::new(),
                normalized: local_id.to_owned(),
                is_local: true,
            };
        }
        // scheme manager package-name version descriptor-tail
        let mut parts = symbol.splitn(5, ' ');
        let scheme = parts.next().unwrap_or_default();
        let manager = parts.next().unwrap_or_default();
        let package_name = parts.next().unwrap_or_default();
        let version = parts.next().unwrap_or_default();
        let normalized = parts.next().unwrap_or_default();
        Self {
            full: symbol.to_owned(),
            scheme: scheme.to_owned(),
            manager: manager.to_owned(),
            package_name: package_name.to_owned(),
            version: version.to_owned(),
            normalized: normalized.to_owned(),
            is_local: false,
        }
    }

    /// The JDK major for `scip-java maven jdk <major> …` symbols.
    #[must_use]
    pub fn jdk_major(&self) -> Option<u32> {
        if self.package_name == "jdk" {
            self.version.parse().ok()
        } else {
            None
        }
    }
}

/// The constructor-union rule: the class symbol of a constructor method
/// symbol, when the tail is `` #`<init>`(). `` or a disambiguated
/// Maps a constructor method symbol to its class symbol for the
/// constructor-union: `` #`<init>`(...). `` must be the symbol's LAST
/// descriptor — the first `)` after the marker must be followed by
/// exactly `.`. A method of a named class declared inside a constructor
/// body (`` #`<init>`().Local#run(). ``) is REJECTED: it unions to its
/// own class, never the enclosing one. The disambiguator is
/// implementation-defined by the SCIP spec, but scip-java v0.14.2 emits
/// `+N` shapes only, so a disambiguator containing `)` is rejected
/// without losing anything real. Returns the FULL class symbol string
/// (`scheme manager name version ` + class descriptor tail).
#[must_use]
pub fn constructor_class_symbol(symbol: &str) -> Option<String> {
    let parsed = ParsedSymbol::parse(symbol);
    if parsed.is_local {
        return None;
    }
    let tail = parsed.normalized.as_str();
    let init_marker = "#`<init>`(";
    let position = tail.rfind(init_marker)?;
    let after = &tail[position + init_marker.len()..];
    // The constructor descriptor must TERMINATE the symbol: the first
    // ')' after the marker is followed by exactly '.' — nothing may be
    // nested under it.
    if after.split_once(')').is_none_or(|(_, rest)| rest != ".") {
        return None;
    }
    let class_tail = &tail[..=position]; // keep the trailing '#'
    let head = &symbol[..symbol.len() - tail.len()];
    Some(format!("{head}{class_tail}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PKG: &str = "scip-java maven maven/com.example/axis1-lombok-app 1.0.0 ";

    #[test]
    fn symbol_scheme_parses_scip_java_maven_head() {
        let symbol = format!("{PKG}com/example/App#main().");
        let parsed = ParsedSymbol::parse(&symbol);
        assert_eq!(parsed.scheme, "scip-java");
        assert_eq!(parsed.manager, "maven");
        assert_eq!(parsed.package_name, "maven/com.example/axis1-lombok-app");
        assert_eq!(parsed.version, "1.0.0");
        assert_eq!(parsed.normalized, "com/example/App#main().");
        assert!(!parsed.is_local);
        assert_eq!(parsed.jdk_major(), None);
    }

    #[test]
    fn symbol_scheme_parses_placeholder_and_jdk_packages() {
        let parsed = ParsedSymbol::parse("scip-java maven . . java/");
        assert_eq!(parsed.package_name, ".");
        assert_eq!(parsed.version, ".");
        assert_eq!(parsed.normalized, "java/");

        let parsed = ParsedSymbol::parse("scip-java maven jdk 25 java/util/Set#");
        assert_eq!(parsed.package_name, "jdk");
        assert_eq!(parsed.jdk_major(), Some(25));
    }

    #[test]
    fn symbol_scheme_parses_locals() {
        let parsed = ParsedSymbol::parse("local 0");
        assert!(parsed.is_local);
        assert_eq!(parsed.normalized, "0");
        assert_eq!(parsed.jdk_major(), None);
    }

    #[test]
    fn symbol_jdk_major_extracted() {
        let parsed = ParsedSymbol::parse("scip-java maven jdk 25 java/lang/String#");
        assert_eq!(parsed.jdk_major(), Some(25));
        // the R5 check's blindness defect: a non-jdk package must not
        // fabricate a major
        let parsed = ParsedSymbol::parse(
            "scip-java maven maven/org.projectlombok/lombok 1.18.48 lombok/Builder#",
        );
        assert_eq!(parsed.jdk_major(), None);
    }

    #[test]
    fn symbol_constructor_union_suffix() {
        let class = format!("{PKG}com/example/Person#");
        let init = format!("{PKG}com/example/Person#`<init>`().");
        assert_eq!(
            constructor_class_symbol(&init).as_deref(),
            Some(class.as_str())
        );

        // disambiguated constructor (ArrayList#`<init>`(+1).)
        assert_eq!(
            constructor_class_symbol("scip-java maven jdk 25 java/util/ArrayList#`<init>`(+1).")
                .as_deref(),
            Some("scip-java maven jdk 25 java/util/ArrayList#")
        );

        // nested classes keep their full class symbol
        let nested = format!("{PKG}com/example/Person#PersonBuilder#`<init>`().");
        assert_eq!(
            constructor_class_symbol(&nested).as_deref(),
            Some(format!("{PKG}com/example/Person#PersonBuilder#").as_str())
        );
    }

    #[test]
    fn symbol_constructor_union_rejects_non_constructors() {
        const PKG: &str = "scip-java maven maven/com.example/app 1.0.0 ";
        // a method with a disambiguator, not <init>
        assert_eq!(
            constructor_class_symbol(&format!("{PKG}com/example/App#greet(+2).")),
            None
        );
        // an <init> method reference with a trailing descriptor after the parens
        // (malformed tail) must not union
        assert_eq!(
            constructor_class_symbol(&format!("{PKG}com/example/App#`<init>`().foo.")),
            None
        );
        // a method of a named class declared INSIDE a constructor body:
        // the constructor descriptor is followed by
        // further descriptors — the method unions to its OWN class,
        // never the enclosing one
        assert_eq!(
            constructor_class_symbol(&format!("{PKG}com/example/C#`<init>`().Local#run().")),
            None
        );
        // locals never union
        assert_eq!(constructor_class_symbol("local 0"), None);
    }

    #[test]
    fn symbol_constructor_union_accepts_any_disambiguator() {
        // The SCIP spec's method disambiguator is implementation-defined;
        // the union must not depend on its shape.
        const PKG: &str = "scip-java maven maven/com.example/app 1.0.0 ";
        for tail in [
            "`<init>`(+1).",
            "`<init>`(string).",
            "`<init>`(+overload-2).",
        ] {
            assert_eq!(
                constructor_class_symbol(&format!("{PKG}com/example/App#{tail}")).as_deref(),
                Some(format!("{PKG}com/example/App#").as_str()),
                "tail {tail:?} must union to the class symbol"
            );
        }
    }
}
