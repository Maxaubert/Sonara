//! Words and numbers as people write them: typographic apostrophes,
//! accented letters, comma lists and doubled consonants before "ing".
use misaki::fallback::{Fallback, FallbackError};
use misaki::{G2P, Language, Lexicon};
use std::sync::Arc;

fn g2p() -> G2P {
    G2P::new(Language::EnglishUS)
}

/// Shows the word the fallback was asked for.
struct Echo;

impl Fallback for Echo {
    fn phonemize(&self, word: &str) -> Result<String, FallbackError> {
        Ok(format!("<{word}>"))
    }
}

#[test]
fn a_typographic_apostrophe_reads_like_the_ascii_one() {
    let g = g2p();
    for (curly, ascii) in [
        ("I don\u{2019}t know.", "I don't know."),
        ("It\u{2019}s done.", "It's done."),
        ("We\u{2019}re here.", "We're here."),
        ("John\u{2019}s file.", "John's file."),
        ("DON\u{2018}T stop.", "DON'T stop."),
    ] {
        assert_eq!(g.g2p(curly).unwrap().0, g.g2p(ascii).unwrap().0, "{curly}");
    }
}

#[test]
fn a_link_marker_still_covers_a_word_with_a_typographic_apostrophe() {
    let g = g2p();
    let (_, tokens) = g.g2p("say [don\u{2019}t](/dˈOnt/) now").unwrap();
    let said: Vec<_> = tokens
        .iter()
        .map(|t| (t.text.as_str(), t.phonemes.as_deref().unwrap()))
        .collect();
    assert_eq!(said[1], ("don't", "dˈOnt"), "{said:?}");
    assert_eq!(said.len(), 3, "{said:?}");
}

#[test]
fn an_accented_word_reads_like_its_plain_spelling() {
    let g = g2p();
    for (accented, plain) in [
        ("The café is open.", "The cafe is open."),
        ("A naïve fix.", "A naive fix."),
        ("CAFÉ", "CAFE"),
        ("two cafés", "two cafes"),
        ("Zoë", "Zoe"),
        // The accent as a mark of its own, as in macOS file names.
        ("A nai\u{308}ve cafe\u{301}.", "A naive cafe."),
    ] {
        assert_eq!(
            g.g2p(accented).unwrap().0,
            g.g2p(plain).unwrap().0,
            "{accented}"
        );
    }
}

#[test]
fn an_unknown_accented_name_reaches_the_fallback_with_every_letter() {
    let g = G2P::with_lexicon(
        Arc::new(Lexicon::new(Language::EnglishUS)),
        Some(Box::new(Echo)),
    );
    for (name, plain) in [
        ("Fjællqvø", "Fjaellqvo"),
        ("Qvåßtł", "Qvasstl"),
        ("Žqœvý", "Zqoevy"),
        ("İqzắt", "Iqzat"),
        ("Nguyễqừ", "Nguyequ"),
    ] {
        assert_eq!(g.g2p(name).unwrap().0.trim(), format!("<{plain}>"));
    }
    // Another script has no plain spelling: it is handed on as it is.
    assert_eq!(g.g2p("Привет").unwrap().0.trim(), "<Привет>");
}

#[test]
fn a_comma_list_without_spaces_is_read_number_by_number() {
    let g = g2p();
    for (list, spaced) in [
        ("steps 1,2,3", "steps 1 , 2 , 3"),
        ("(10,20)", "( 10 , 20 )"),
        ("3,5", "3 , 5"),
        ("1,2345", "1 , 2345"),
    ] {
        let words = |t: &str| {
            let ps = g.g2p(t).unwrap().0;
            ps.split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(words(list), words(spaced), "{list}");
    }
    for (grouped, plain) in [
        ("1,024", "1024"),
        ("1,234,567", "1234567"),
        ("-1,024", "-1024"),
    ] {
        assert_eq!(
            g.g2p(grouped).unwrap().0,
            g.g2p(plain).unwrap().0,
            "{grouped}"
        );
    }
}

#[test]
fn a_comma_between_words_is_only_a_comma() {
    let g = g2p();
    assert_eq!(g.g2p(",").unwrap().0, ", ");
    let ps = g.g2p("Hello, world.").unwrap().0;
    assert!(ps.contains(" , ") && !ps.contains("  "), "{ps:?}");
}

#[test]
fn a_doubled_consonant_before_ing_reads_as_the_word_and_ing() {
    let lex = Lexicon::new(Language::EnglishUS);
    for (word, stem) in [
        ("grepping", "grep"),
        ("blogging", "blog"),
        ("globbing", "glob"),
    ] {
        let ps = |w: &str| lex.get_word(w, "NN", None, None).map(|(p, _)| p);
        let stem_ps = ps(stem).unwrap_or_else(|| panic!("{stem} is not in the lexicon"));
        assert_eq!(ps(word), Some(format!("{stem_ps}ɪŋ")), "{word}");
    }
    // Not doubled: no stem is made up.
    assert_eq!(lex.stem_ing("blogxing", "NN", None, None), None);
}
