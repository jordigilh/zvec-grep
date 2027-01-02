//! Hand-written SCIP protobuf messages (scip-code schema as emitted by
//! scip-java v0.14.2). Field numbers are explicit; unknown fields are
//! skipped by prost, so upstream additions stay safe. No `protoc` runs at
//! build time (DD `proto.rs`, docs/design/scip-java-indexer-206-20270101.md).

use prost::Message;

#[derive(Clone, PartialEq, Message)]
pub struct Index {
    #[prost(message, optional, tag = "1")]
    pub metadata: Option<Metadata>,
    #[prost(message, repeated, tag = "2")]
    pub documents: Vec<Document>,
    #[prost(message, repeated, tag = "3")]
    pub external_symbols: Vec<SymbolInformation>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Metadata {
    #[prost(message, optional, tag = "2")]
    pub tool_info: Option<ToolInfo>,
    #[prost(string, tag = "3")]
    pub project_root: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ToolInfo {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub version: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct Document {
    #[prost(string, tag = "1")]
    pub relative_path: String,
    #[prost(message, repeated, tag = "2")]
    pub occurrences: Vec<Occurrence>,
    #[prost(message, repeated, tag = "3")]
    pub symbols: Vec<SymbolInformation>,
    #[prost(string, tag = "4")]
    pub language: String,
    #[prost(int32, tag = "6")]
    pub position_encoding: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct Occurrence {
    /// Deprecated packed range `[startLine, startCharacter, endCharacter]` or
    /// `[startLine, startCharacter, endLine, endCharacter]`. Decodes in both
    /// packed and unpacked wire forms.
    #[prost(int32, repeated, packed = "true", tag = "1")]
    pub range: Vec<i32>,
    #[prost(string, tag = "2")]
    pub symbol: String,
    #[prost(int32, tag = "3")]
    pub symbol_roles: i32,
    /// Deprecated packed enclosing range; same encoding as `range`.
    #[prost(int32, repeated, packed = "true", tag = "7")]
    pub enclosing_range: Vec<i32>,
    #[prost(oneof = "occurrence::TypedRange", tags = "8, 9")]
    pub typed_range: Option<occurrence::TypedRange>,
    #[prost(oneof = "occurrence::TypedEnclosingRange", tags = "10, 11")]
    pub typed_enclosing_range: Option<occurrence::TypedEnclosingRange>,
}

/// Nested message and oneof types for [`Occurrence`].
pub mod occurrence {
    #[derive(Clone, PartialEq, ::prost::Oneof)]
    pub enum TypedRange {
        #[prost(message, tag = "8")]
        SingleLine(super::SingleLineRange),
        #[prost(message, tag = "9")]
        MultiLine(super::MultiLineRange),
    }

    #[derive(Clone, PartialEq, ::prost::Oneof)]
    pub enum TypedEnclosingRange {
        #[prost(message, tag = "10")]
        SingleLine(super::SingleLineRange),
        #[prost(message, tag = "11")]
        MultiLine(super::MultiLineRange),
    }
}

#[derive(Clone, Copy, PartialEq, Message)]
pub struct SingleLineRange {
    #[prost(int32, tag = "1")]
    pub line: i32,
    #[prost(int32, tag = "2")]
    pub start_character: i32,
    #[prost(int32, tag = "3")]
    pub end_character: i32,
}

#[derive(Clone, Copy, PartialEq, Message)]
pub struct MultiLineRange {
    #[prost(int32, tag = "1")]
    pub start_line: i32,
    #[prost(int32, tag = "2")]
    pub start_character: i32,
    #[prost(int32, tag = "3")]
    pub end_line: i32,
    #[prost(int32, tag = "4")]
    pub end_character: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct SymbolInformation {
    #[prost(string, tag = "1")]
    pub symbol: String,
    #[prost(string, repeated, tag = "3")]
    pub documentation: Vec<String>,
    #[prost(message, repeated, tag = "4")]
    pub relationships: Vec<Relationship>,
    #[prost(int32, tag = "5")]
    pub kind: i32,
    #[prost(string, tag = "6")]
    pub display_name: String,
    #[prost(string, tag = "8")]
    pub enclosing_symbol: String,
}

/// The scip-code `Relationship` message mirrors the wire schema: five
/// fields, four of them booleans (R9 stores all four flags).
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, PartialEq, Message)]
pub struct Relationship {
    #[prost(string, tag = "1")]
    pub symbol: String,
    #[prost(bool, tag = "2")]
    pub is_reference: bool,
    #[prost(bool, tag = "3")]
    pub is_implementation: bool,
    #[prost(bool, tag = "4")]
    pub is_type_definition: bool,
    #[prost(bool, tag = "5")]
    pub is_definition: bool,
}

/// A normalized half-open `[start, end)` source range, the shape both typed
/// range forms decode into. A `multi_line_range` that happens to fit one
/// line is accepted (the schema's consumer-MUST).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceRange {
    pub start_line: i32,
    pub start_character: i32,
    pub end_line: i32,
    pub end_character: i32,
}

/// The `SymbolRole::Definition` bit (scip.proto `SymbolRole`).
pub const SYMBOL_ROLE_DEFINITION: i32 = 0x1;

impl Occurrence {
    /// The occurrence's own token range: `typed_range` when present (it takes
    /// precedence), else the deprecated `range` array.
    #[must_use]
    pub fn resolved_range(&self) -> Option<SourceRange> {
        match &self.typed_range {
            Some(occurrence::TypedRange::SingleLine(range)) => Some(SourceRange {
                start_line: range.line,
                start_character: range.start_character,
                end_line: range.line,
                end_character: range.end_character,
            }),
            Some(occurrence::TypedRange::MultiLine(range)) => Some(SourceRange {
                start_line: range.start_line,
                start_character: range.start_character,
                end_line: range.end_line,
                end_character: range.end_character,
            }),
            None => deprecated_range(&self.range),
        }
    }

    /// The enclosing definition range, same precedence rules.
    #[must_use]
    pub fn resolved_enclosing_range(&self) -> Option<SourceRange> {
        match &self.typed_enclosing_range {
            Some(occurrence::TypedEnclosingRange::SingleLine(range)) => Some(SourceRange {
                start_line: range.line,
                start_character: range.start_character,
                end_line: range.line,
                end_character: range.end_character,
            }),
            Some(occurrence::TypedEnclosingRange::MultiLine(range)) => Some(SourceRange {
                start_line: range.start_line,
                start_character: range.start_character,
                end_line: range.end_line,
                end_character: range.end_character,
            }),
            None => deprecated_range(&self.enclosing_range),
        }
    }
}

fn deprecated_range(range: &[i32]) -> Option<SourceRange> {
    match range {
        [line, start, end] => Some(SourceRange {
            start_line: *line,
            start_character: *start,
            end_line: *line,
            end_character: *end,
        }),
        [start_line, start_character, end_line, end_character] => Some(SourceRange {
            start_line: *start_line,
            start_character: *start_character,
            end_line: *end_line,
            end_character: *end_character,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single(line: i32, start: i32, end: i32) -> occurrence::TypedRange {
        occurrence::TypedRange::SingleLine(SingleLineRange {
            line,
            start_character: start,
            end_character: end,
        })
    }

    #[test]
    fn proto_decodes_typed_and_deprecated_ranges() {
        let typed = Occurrence {
            range: vec![9, 9, 9, 9],
            symbol: "sym".into(),
            symbol_roles: 1,
            enclosing_range: vec![],
            typed_range: Some(single(2, 7, 11)),
            typed_enclosing_range: None,
        };
        let mut buf = Vec::new();
        typed.encode(&mut buf).expect("encode");
        let decoded = Occurrence::decode(buf.as_slice()).expect("decode");
        // typed_range takes precedence over the deprecated range field
        assert_eq!(
            decoded.resolved_range(),
            Some(SourceRange {
                start_line: 2,
                start_character: 7,
                end_line: 2,
                end_character: 11,
            })
        );

        let deprecated = Occurrence {
            range: vec![2, 7, 4, 11],
            symbol: "sym".into(),
            symbol_roles: 0,
            enclosing_range: vec![],
            typed_range: None,
            typed_enclosing_range: None,
        };
        let mut buf = Vec::new();
        deprecated.encode(&mut buf).expect("encode");
        let decoded = Occurrence::decode(buf.as_slice()).expect("decode");
        assert_eq!(
            decoded.resolved_range(),
            Some(SourceRange {
                start_line: 2,
                start_character: 7,
                end_line: 4,
                end_character: 11,
            })
        );

        // the UNPACKED wire form of the deprecated field: hand-encoded,
        // one key+varint pair per element (prost's encoder always emits
        // packed; consumers must accept both — finding m7)
        let mut buf = Vec::new();
        for value in [2i32, 7, 11] {
            prost::encoding::encode_key(1, prost::encoding::WireType::Varint, &mut buf);
            prost::encoding::encode_varint(u64::from(value.cast_unsigned()), &mut buf);
        }
        Occurrence {
            range: vec![],
            symbol: "sym".into(),
            symbol_roles: 0,
            enclosing_range: vec![],
            typed_range: None,
            typed_enclosing_range: None,
        }
        .encode(&mut buf)
        .expect("encode");
        let decoded = Occurrence::decode(buf.as_slice()).expect("decode");
        assert_eq!(
            decoded.resolved_range(),
            Some(SourceRange {
                start_line: 2,
                start_character: 7,
                end_line: 2,
                end_character: 11,
            })
        );

        let three_element = Occurrence {
            range: vec![2, 7, 11],
            symbol: "sym".into(),
            symbol_roles: 0,
            enclosing_range: vec![],
            typed_range: None,
            typed_enclosing_range: None,
        };
        let mut buf = Vec::new();
        three_element.encode(&mut buf).expect("encode");
        let decoded = Occurrence::decode(buf.as_slice()).expect("decode");
        assert_eq!(
            decoded.resolved_range(),
            Some(SourceRange {
                start_line: 2,
                start_character: 7,
                end_line: 2,
                end_character: 11,
            })
        );
    }

    #[test]
    fn proto_both_enclosing_range_oneofs() {
        // field 10 (typed enclosing single-line) must not be read as
        // field 8 (typed range) or vice versa
        let occurrence = Occurrence {
            range: vec![],
            symbol: "sym".into(),
            symbol_roles: 0,
            enclosing_range: vec![],
            typed_range: Some(single(1, 0, 3)),
            typed_enclosing_range: Some(occurrence::TypedEnclosingRange::MultiLine(
                MultiLineRange {
                    start_line: 1,
                    start_character: 0,
                    end_line: 9,
                    end_character: 1,
                },
            )),
        };
        let mut buf = Vec::new();
        occurrence.encode(&mut buf).expect("encode");
        let decoded = Occurrence::decode(buf.as_slice()).expect("decode");
        assert_eq!(
            decoded.resolved_range().map(|r| (r.start_line, r.end_line)),
            Some((1, 1))
        );
        assert_eq!(
            decoded
                .resolved_enclosing_range()
                .map(|r| (r.start_line, r.end_line)),
            Some((1, 9))
        );
    }

    #[test]
    fn proto_multi_line_range_fits_one_line() {
        // schema consumer-MUST: a multi-line encoding of a single-line range
        // is accepted and normalized
        let occurrence = Occurrence {
            range: vec![],
            symbol: "sym".into(),
            symbol_roles: 0,
            enclosing_range: vec![],
            typed_range: Some(occurrence::TypedRange::MultiLine(MultiLineRange {
                start_line: 5,
                start_character: 2,
                end_line: 5,
                end_character: 8,
            })),
            typed_enclosing_range: None,
        };
        let mut buf = Vec::new();
        occurrence.encode(&mut buf).expect("encode");
        let decoded = Occurrence::decode(buf.as_slice()).expect("decode");
        assert_eq!(
            decoded.resolved_range(),
            Some(SourceRange {
                start_line: 5,
                start_character: 2,
                end_line: 5,
                end_character: 8,
            })
        );
    }

    #[test]
    fn proto_unknown_fields_are_skipped() {
        // encode an Occurrence carrying a field number we do not model
        // (e.g. syntax_kind = 5) by hand and confirm decode survives
        let mut buf = Vec::new();
        prost::encoding::encode_key(5, prost::encoding::WireType::Varint, &mut buf);
        prost::encoding::encode_varint(27, &mut buf);
        super::Occurrence {
            range: vec![],
            symbol: "sym".into(),
            symbol_roles: 0,
            enclosing_range: vec![],
            typed_range: None,
            typed_enclosing_range: None,
        }
        .encode(&mut buf)
        .expect("encode");
        let decoded = Occurrence::decode(buf.as_slice()).expect("decode");
        assert_eq!(decoded.symbol, "sym");
    }

    #[test]
    fn index_round_trips_documents_and_external_symbols() {
        let index = Index {
            metadata: Some(Metadata {
                tool_info: Some(ToolInfo {
                    name: "scip-java".into(),
                    version: "0.14.2".into(),
                }),
                project_root: "file:///repo".into(),
            }),
            documents: vec![Document {
                relative_path: "src/A.java".into(),
                occurrences: vec![Occurrence {
                    range: vec![],
                    symbol: "scip-java maven jdk 25 java/util/Set#".into(),
                    symbol_roles: SYMBOL_ROLE_DEFINITION,
                    enclosing_range: vec![],
                    typed_range: Some(single(0, 4, 8)),
                    typed_enclosing_range: None,
                }],
                symbols: vec![SymbolInformation {
                    symbol: "scip-java maven jdk 25 java/util/Set#".into(),
                    documentation: vec!["doc".into()],
                    relationships: vec![Relationship {
                        symbol: "other".into(),
                        is_reference: true,
                        is_implementation: false,
                        is_type_definition: false,
                        is_definition: false,
                    }],
                    kind: 7,
                    display_name: "Set".into(),
                    enclosing_symbol: String::new(),
                }],
                language: "java".into(),
                position_encoding: 0,
            }],
            external_symbols: vec![SymbolInformation {
                symbol: "scip-java maven jdk 25 java/lang/String#".into(),
                documentation: vec![],
                relationships: vec![],
                kind: 7,
                display_name: "String".into(),
                enclosing_symbol: String::new(),
            }],
        };
        let mut buf = Vec::new();
        index.encode(&mut buf).expect("encode");
        let decoded = Index::decode(buf.as_slice()).expect("decode");
        assert_eq!(decoded, index);
    }
}
