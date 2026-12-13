//! Differential and regression checks for the saved match index.
use super::*;
impl Matcher {
    pub(super) fn locations(
        &self,
        text: &str,
        boundary: &str,
        field: &str,
        limit: usize,
        skip: &mut usize,
    ) -> Vec<TrafficSearchMatch> {
        let input = Source::text(text);
        let mut spans = Vec::new();
        self.cursor()
            .find(&input, &AtomicBool::new(false), |_, span| {
                if *skip > 0 {
                    *skip -= 1;
                } else if spans.len() < limit {
                    spans.push(span);
                }
                Ok(())
            })
            .unwrap();
        index::test_matches(&input, boundary, field, &spans)
    }
}
mod tests {
    use super::*;
    fn literal(pattern: &str, accents: bool) -> Matcher {
        Matcher::Text(stream::Literal::new(
            &normalize(pattern, false, accents),
            false,
            accents,
        ))
    }
    fn regex(pattern: &str) -> Matcher {
        Matcher::new(&TrafficSearchRequest {
            operation_id: "test".into(),
            pattern: pattern.into(),
            mode: TrafficSearchMode::Regex,
            case_sensitive: true,
            ignore_diacritics: false,
            metadata: true,
            request_headers: false,
            response_headers: false,
            request_bodies: false,
            response_bodies: false,
            body_limit_bytes: None,
        })
        .unwrap()
    }
    #[test]
    fn highlights_original_composed_and_decomposed_accents_after_surrogate_pair() {
        let rows = literal("cafe", true).locations(
            "😀 Café / Cafe\u{301}",
            "client-response",
            "body",
            201,
            &mut 0,
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].matched, "Café");
        assert_eq!((rows[0].start_utf16, rows[0].end_utf16), (3, 7));
        assert_eq!(rows[1].matched, "Cafe\u{301}");
        assert_eq!((rows[1].start_utf16, rows[1].end_utf16), (10, 15));
    }
    #[test]
    fn case_expansions_and_contextual_lowercase_map_back_to_original_scalars() {
        let rows = literal("i", false).locations("😀İ", "client-request", "header", 201, &mut 0);
        assert_eq!(rows[0].matched, "İ");
        assert_eq!((rows[0].start_utf16, rows[0].end_utf16), (2, 3));
        assert!(literal("ς", false).matches("\u{A7CE}Σ"));
        assert!(!literal("σ", false).matches("\u{A7CE}Σ"));
        let rows = literal("ς", false).locations("ΟΣ", "metadata", "URL", 201, &mut 0);
        assert_eq!(rows[0].matched, "Σ");
        assert_eq!((rows[0].start_utf16, rows[0].end_utf16), (1, 2));
    }
    #[test]
    fn regex_zero_width_and_unicode_spans_use_original_utf16_positions() {
        let matcher = regex("^|café|$");
        let rows = matcher.locations("😀 café ", "client-response", "body", 201, &mut 0);
        assert_eq!(rows.len(), 3);
        assert_eq!((rows[0].start_utf16, rows[0].end_utf16), (0, 0));
        assert_eq!(rows[1].matched, "café");
        assert_eq!((rows[1].start_utf16, rows[1].end_utf16), (3, 7));
        assert_eq!((rows[2].start_utf16, rows[2].end_utf16), (8, 8));
    }
    #[test]
    fn occurrences_and_contexts_are_bounded_without_shortening_real_offsets() {
        let rows = literal("x", false).locations(
            &"x".repeat(10000),
            "client-response",
            "body",
            201,
            &mut 0,
        );
        assert_eq!(rows.len(), 201);
        let rows =
            regex(".+").locations(&"😀".repeat(10000), "client-response", "body", 201, &mut 0);
        assert!(rows[0].shortened);
        assert_eq!(rows[0].matched.chars().count(), 160);
        assert_eq!(rows[0].end_utf16, 20000);
    }

    fn streaming(matcher: &Matcher, text: &str) -> Vec<stream::Span> {
        let mut cursor = matcher.cursor();
        let mut spans = Vec::new();
        let mut base = 0;
        let mut end = 0;
        loop {
            end = text.ceil_char_boundary((end + stream::CHUNK).min(text.len()));
            let input = Source::part(&text[base..end], base, end == text.len());
            cursor
                .find(&input, &AtomicBool::new(false), |_, hit| {
                    spans.push(hit);
                    Ok(())
                })
                .unwrap();
            if end == text.len() {
                break;
            }
            base = text.floor_char_boundary(cursor.retain_from());
        }
        spans
    }

    #[test]
    fn fixed_repetitions_use_a_linear_scan_without_changing_case_rules() {
        let input = "a".repeat(stream::CHUNK * 2) + "b";
        for pattern in ["a{32768}b", "(?i)a{32768}B"] {
            let matcher = regex(pattern);
            assert!(matches!(matcher, Matcher::Text(_)), "{pattern}");
            let hits = streaming(&matcher, &input);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].start.byte, input.len() - 32769);
        }
        for pattern in [
            "(?i:a)B", "(?i:k)", "(?i:s)", "(?i-u:k)", "A(?i:B)", "İ", "a{2,3}",
        ] {
            let text = "AB Ab ab aB K \u{212a} ſ S İ aaa ".repeat(200);
            let matches = streaming(&regex(pattern), &text)
                .into_iter()
                .map(|hit| hit.start.byte..hit.end.byte)
                .collect::<Vec<_>>();
            let expected = regex::Regex::new(pattern)
                .unwrap()
                .find_iter(&text)
                .map(|hit| hit.range())
                .collect::<Vec<_>>();
            assert_eq!(matches, expected, "{pattern}");
        }
    }

    #[test]
    fn long_literal_fallbacks_preserve_leftmost_priority_across_windows() {
        let matcher = regex("a{70000}Z|a");
        assert!(matches!(matcher, Matcher::Alternatives(_)));
        let text = "a".repeat(140_000) + "Z";
        let hits = streaming(&matcher, &text);
        assert_eq!(hits.len(), 70_001);
        assert_eq!(hits[70_000].start.byte, 70_000);
        assert_eq!(hits[70_000].end.byte, text.len());
        for pattern in ["a|aaa", "aaa|a", "ab|bbb|bb", "😀a|😀|aa", "(?i:aa)|Bb"] {
            let text = "aaabbbbb😀aaa".repeat(500);
            let actual = streaming(&regex(pattern), &text)
                .into_iter()
                .map(|hit| hit.start.byte..hit.end.byte)
                .collect::<Vec<_>>();
            let expected = regex::Regex::new(pattern)
                .unwrap()
                .find_iter(&text)
                .map(|hit| hit.range())
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "{pattern}");
        }
    }

    #[test]
    fn streaming_regex_agrees_with_contiguous_engine() {
        let text = format!(
            "start😀{}\r\ncafé Straße τέλος bbbb 🚦!\nxx{}z",
            " ".repeat(stream::CHUNK - 13),
            "y".repeat(stream::CHUNK + 3)
        );
        for pattern in [
            r"^|$|\b",
            r"(?mR)^.*$",
            r"(?s)^start.+z$",
            r"(?i)CAFÉ|\p{Greek}+",
            r"\b[[:alpha:]]+\b",
            r"(?s)start.*missing|start|x+",
            r"(?s).*?🚦|!\n",
            r"(?-u:\b)z",
            r"xx(y+z|y+)|y{4}",
            r"bb(b+|b)|🚦",
            r"\A|\z",
            r"(?m)^|z?$",
            r"(?:start|x)[\s\S]*?(?:\r\n|z)",
            r"(?s).+",
            r"(?s)start.*x|🚦",
            r"(?m:$)|(?m:^)",
        ] {
            let matcher = regex(pattern);
            let actual = streaming(&matcher, &text);
            let expected = regex::Regex::new(pattern).unwrap();
            let expected = expected
                .find_iter(&text)
                .map(|hit| {
                    let point = |byte| stream::Position {
                        byte,
                        utf16: text[..byte].encode_utf16().count(),
                    };
                    stream::Span {
                        start: point(hit.start()),
                        end: point(hit.end()),
                    }
                })
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "{pattern}");
        }
    }

    #[test]
    fn literal_handles_boundaries_normalization_and_arbitrary_pattern_length() {
        let pattern = "ab".repeat(stream::CHUNK) + "c";
        let text = "😀".repeat(5) + &"ab".repeat(stream::CHUNK + 2) + "c";
        let hits = streaming(&literal(&pattern, false), &text);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].start.utf16, 14);
        assert_eq!(hits[0].end.byte, text.len());
        let text = " ".repeat(stream::CHUNK - 5) + "CAFÉ\u{301}💻cafe\u{301}";
        let matches = literal("cafe", true).locations(&text, "body", "body", 200, &mut 0);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].matched, "CAFÉ\u{301}");
        assert_eq!(matches[1].matched, "cafe\u{301}");
        assert_eq!(matches[1].start_utf16, stream::CHUNK + 2);
        let text =
            " ".repeat(stream::CHUNK - 3) + "ΟΣ" + &"\u{301}".repeat(stream::CHUNK) + "A ΟΣ.";
        let spans = streaming(&literal("σ", false), &text);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].start.utf16, stream::CHUNK - 2);
    }

    #[test]
    fn streaming_matcher_observes_cancellation_during_each_mode() {
        let text = "😀".repeat(stream::CHUNK);
        for matcher in [literal("😀", false), regex("😀")] {
            let cancel = AtomicBool::new(false);
            let mut count = 0;
            let result = matcher
                .cursor()
                .find(&Source::text(&text), &cancel, |_, _| {
                    count += 1;
                    cancel.store(true, Ordering::Release);
                    Ok(())
                });
            assert!(result.is_err());
            assert!(count < stream::CHUNK);
        }
    }
    #[test]
    fn normalized_hits_sharing_a_hangul_syllable_keep_all_context() {
        let gap = "😀".repeat(241);
        let text = format!("가{gap}가{gap}가");
        let hits = literal(&format!("ᅡ{gap}ᄀ"), true).locations(&text, "body", "body", 200, &mut 0);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[1].before, "😀".repeat(80));
    }

    #[test]
    fn adjacent_hits_retain_both_contexts_after_a_long_match() {
        let text = "😀".repeat(1000) + "b";
        let hits = regex("😀+|b").locations(&text, "body", "body", 200, &mut 0);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].after, "b");
        assert!(hits[0].shortened);
        assert_eq!(hits[1].before, "😀".repeat(80));
        assert_eq!(hits[1].start_utf16, 2000);
    }
}
