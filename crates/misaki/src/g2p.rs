use crate::fallback::{Fallback, FallbackError};
use crate::language::Language;
use crate::languages::{LanguageRules, english::English};
use crate::lexicon::Lexicon;
use crate::tagger::PerceptronTagger;
use crate::token::MToken;
use num2words::Num2Words;
use regex::Regex;
use std::collections::HashMap;
use std::sync::Arc;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum G2PError {
    #[error("fallback error: {0}")]
    Fallback(#[from] FallbackError),
}

/// A per-word override parsed from `[text](feature)` markdown-link syntax.
///
/// Matches the set of features accepted by Python misaki's
/// `Lexicon.preprocess` in `misaki/en.py`. The four shapes are:
///
/// * `[hello](+2)` / `[hello](-1)` / `[hello](2)`: integer stress
/// * `[hello](0.5)` / `(+0.5)` / `(-0.5)`: half-stress (these literals only)
/// * `[xyzzy](/həˈloʊ/)`: direct phoneme override
/// * `[5](#cardinal#)`: number-formatting flags
///
/// Anything else (including `=` or plain words) is dropped silently, matching
/// the upstream `else: f = None` branch.
#[derive(Debug, Clone, PartialEq)]
pub enum LinkFeature {
    Stress(f64),
    Phonemes(String),
    NumFlags(String),
}

/// A parsed `[text](feature)` marker, anchored to byte offsets in the
/// stripped text returned by [`G2P::preprocess_links`].
#[derive(Debug, Clone)]
pub struct LinkMarker {
    pub byte_start: usize,
    pub byte_end: usize,
    pub feature: LinkFeature,
}

fn parse_link_feature(raw: &str) -> Option<LinkFeature> {
    // Mirrors the feature-parsing ladder in misaki/en.py::Lexicon.preprocess.
    // No trim: the inner text is consumed verbatim.
    if raw.is_empty() {
        return None;
    }

    // Integer stress: optional leading + or -, then all-ASCII-digit body.
    // Python: `is_digit(f[1 if f[:1] in ('-','+') else 0:])`.
    let body = match raw.as_bytes()[0] {
        b'+' | b'-' => &raw[1..],
        _ => raw,
    };
    if !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(n) = raw.parse::<i32>() {
            return Some(LinkFeature::Stress(n as f64));
        }
    }

    // Half stress: only the three literals Python recognises.
    match raw {
        "0.5" | "+0.5" => return Some(LinkFeature::Stress(0.5)),
        "-0.5" => return Some(LinkFeature::Stress(-0.5)),
        _ => {}
    }

    // /phonemes/: Python strips one leading slash and all trailing slashes
    // (via `f[1:].rstrip('/')` at parse and `v.lstrip('/')` at apply time).
    if raw.len() > 1 && raw.starts_with('/') && raw.ends_with('/') {
        let inner = raw[1..].trim_end_matches('/');
        return Some(LinkFeature::Phonemes(inner.to_string()));
    }

    // #num_flags#: same lstrip/rstrip semantics as the phoneme branch.
    if raw.len() > 1 && raw.starts_with('#') && raw.ends_with('#') {
        let inner = raw[1..].trim_end_matches('#');
        return Some(LinkFeature::NumFlags(inner.to_string()));
    }

    None
}

pub struct G2P {
    pub lexicon: Arc<Lexicon>,
    pub unk: String,
    word_regex: Regex,
    subtoken_regex: Regex,
    link_regex: Regex,
    tagger: PerceptronTagger,
    rules: Box<dyn LanguageRules>,
    fallback: Option<Box<dyn Fallback>>,
}

impl G2P {
    pub fn new(lang: Language) -> Self {
        Self::with_lexicon(Arc::new(Lexicon::new(lang)), None)
    }

    /// A G2P on a lexicon the caller built (and may share with its
    /// fallback), with an optional fallback for words it does not know.
    pub fn with_lexicon(lexicon: Arc<Lexicon>, fallback: Option<Box<dyn Fallback>>) -> Self {
        let lang = lexicon.lang;
        // Regex for subtokenization with better UTF-8 support using Unicode properties
        let subtoken_regex = Regex::new(
            r"(?x)
            ^['‘’]+ |
            (?:^-)?(?:\d?[,.]?\d)+ |
            [\-_]+ |
            ['‘’]{2,} |
            \p{L}[\p{L}\u{300}-\u{36F}]*(?:['‘’]\p{L}[\p{L}\u{300}-\u{36F}]*)* |
            [^\s\-_0-9\p{L}''] |
            ['‘’]+$
        ",
        )
        .unwrap();

        let weights_json = crate::data::tagger_weights();
        let classes_txt = crate::data::TAGGER_CLASSES;
        let tags_json = crate::data::tagger_tags();

        let rules: Box<dyn LanguageRules> = match lang {
            Language::EnglishUS => Box::new(English),
        };

        // Mirrors `LINK_REGEX = re.compile(r'\[([^\]]+)\]\(([^\)]*)\)')`
        // from misaki/en.py.
        let link_regex = Regex::new(r"\[([^\]]+)\]\(([^\)]*)\)").unwrap();

        Self {
            lexicon,
            unk: "❓".to_string(),
            word_regex: Regex::new(r"\S+").unwrap(),
            subtoken_regex,
            link_regex,
            tagger: PerceptronTagger::new(&weights_json, classes_txt, &tags_json),
            rules,
            fallback,
        }
    }

    pub fn with_fallback(lang: Language, fallback: Option<Box<dyn Fallback>>) -> Self {
        let mut g2p = Self::new(lang);
        g2p.fallback = fallback;
        g2p
    }

    /// Legacy preprocess shape, kept for API compatibility.
    ///
    /// The third return value (token-index → feature) is intentionally empty
    /// Markers are now exposed via [`G2P::preprocess_links`] using byte
    /// offsets, which compose with our subtokenizer (Python misaki keys
    /// features by spaCy-tokenized index; we don't have spaCy).
    pub fn preprocess(&self, text: &str) -> (String, Vec<String>, HashMap<usize, String>) {
        let (stripped, _) = self.preprocess_links(text);
        let tokens: Vec<String> = stripped.split_whitespace().map(|s| s.to_string()).collect();
        (stripped, tokens, HashMap::new())
    }

    /// Parse `[text](feature)` markers from `text` and return the stripped
    /// text along with markers anchored to byte ranges in the stripped text.
    ///
    /// Mirrors the parsing half of `Lexicon.preprocess` in misaki/en.py.
    pub fn preprocess_links(&self, text: &str) -> (String, Vec<LinkMarker>) {
        let mut stripped = String::with_capacity(text.len());
        let mut markers: Vec<LinkMarker> = Vec::new();
        let mut last_end = 0usize;
        for caps in self.link_regex.captures_iter(text) {
            let whole = caps.get(0).unwrap();
            let inner = caps.get(1).unwrap().as_str();
            let feat_str = caps.get(2).unwrap().as_str();
            stripped.push_str(&text[last_end..whole.start()]);
            let start = stripped.len();
            stripped.push_str(inner);
            let end = stripped.len();
            if let Some(feature) = parse_link_feature(feat_str) {
                markers.push(LinkMarker {
                    byte_start: start,
                    byte_end: end,
                    feature,
                });
            }
            last_end = whole.end();
        }
        stripped.push_str(&text[last_end..]);
        (stripped, markers)
    }

    pub fn tokenize(&self, text: &str) -> Vec<MToken> {
        self.tokenize_with_offsets(text)
            .into_iter()
            .map(|(tk, _)| tk)
            .collect()
    }

    /// Tokenize, returning each subtoken alongside its byte range in `text`.
    ///
    /// Needed to map [`LinkMarker`] byte ranges (from
    /// [`G2P::preprocess_links`]) onto specific [`MToken`]s after
    /// subtokenization. The Python equivalent uses spaCy's
    /// `Alignment.from_strings` against a whitespace-split token list; we use
    /// byte offsets instead, which is more robust to subtoken splits.
    pub fn tokenize_with_offsets(&self, text: &str) -> Vec<(MToken, std::ops::Range<usize>)> {
        let mut tokens = Vec::new();

        for mat in self.word_regex.find_iter(text) {
            let word = mat.as_str();
            let word_start = mat.start();
            let subtokens: Vec<regex::Match> = self.subtoken_regex.find_iter(word).collect();

            if subtokens.is_empty() {
                let tk = MToken::new(word.to_string(), "NN".to_string(), " ".to_string());
                tokens.push((tk, word_start..mat.end()));
            } else {
                for sub in subtokens {
                    let s = word_start + sub.start();
                    let e = word_start + sub.end();
                    // Inside a word a typographic apostrophe is the ASCII one,
                    // so the tagger and the lexicon see "don't".
                    let word = if sub.as_str().starts_with(char::is_alphabetic) {
                        sub.as_str().replace(['\u{2018}', '\u{2019}'], "'")
                    } else {
                        sub.as_str().to_string()
                    };
                    let tk = MToken::new(word, "NN".to_string(), " ".to_string());
                    tokens.push((tk, s..e));
                }
            }
        }

        tokens
    }

    pub fn g2p(&self, text: &str) -> Result<(String, Vec<MToken>), G2PError> {
        // Parse `[text](feature)` markers and attach them to the subtokens
        // whose byte range falls inside the marker span. Mirrors the
        // `Lexicon.tokenize` feature-application pass in misaki/en.py.
        let (processed_text, markers) = self.preprocess_links(text);
        let mut tokens_with_spans = self.tokenize_with_offsets(&processed_text);

        for marker in &markers {
            let mut first_in_span = true;
            for (tk, span) in tokens_with_spans.iter_mut() {
                if span.start >= marker.byte_start && span.end <= marker.byte_end {
                    match &marker.feature {
                        LinkFeature::Stress(s) => {
                            tk.underscore_mut().stress = Some(*s);
                        }
                        LinkFeature::Phonemes(p) => {
                            // Only the head subtoken receives the override;
                            // trailing subtokens are blanked so the main loop
                            // skips them. Matches Python's
                            // `phonemes = v.lstrip('/') if i == 0 else ''`.
                            if first_in_span {
                                tk.phonemes = Some(p.clone());
                            } else {
                                tk.phonemes = Some(String::new());
                            }
                        }
                        LinkFeature::NumFlags(flags) => {
                            tk.underscore_mut().num_flags = flags.clone();
                        }
                    }
                    first_in_span = false;
                }
            }
        }

        self.join_number_possessives(&processed_text, &mut tokens_with_spans);

        let mut tokens: Vec<MToken> = tokens_with_spans.into_iter().map(|(tk, _)| tk).collect();

        // Collect words for tagging
        let words_owned: Vec<String> = tokens.iter().map(|tk| tk.text.clone()).collect();
        let words: Vec<&str> = words_owned.iter().map(|s| s.as_str()).collect();
        let tags = self.tagger.tag(&words);

        // Process tokens in reverse order (like Python) to build context
        let mut contexts: Vec<crate::lexicon::TokenContext> =
            vec![crate::lexicon::TokenContext::default(); tokens.len()];

        // First, set tags
        for (tk, tag) in tokens.iter_mut().zip(tags.iter()) {
            tk.tag = tag.tag.clone();
        }
        settle_content(&mut tokens);
        settle_live(&mut tokens);
        settle_read(&mut tokens);

        // Process in reverse to build context from future tokens
        for i in (0..tokens.len()).rev() {
            let word = tokens[i].text.clone();
            let tag = tokens[i].tag.clone();
            // An explicit `[word](+N)` marker takes precedence over
            // capitalization-derived stress, matching Python misaki which
            // writes `tk._.stress = v` before the lexicon lookup runs.
            let stress = tokens[i].underscore().stress.or_else(|| {
                if word == word.to_lowercase() {
                    None
                } else if word == word.to_uppercase() {
                    Some(self.lexicon.cap_stresses.1)
                } else {
                    Some(self.lexicon.cap_stresses.0)
                }
            });

            // Determine context from next token
            if i < tokens.len() - 1 {
                let next_word = &tokens[i + 1].text;
                // The next token's pass already set `future_vowel` from its
                // phonemes ("hour" starts with a vowel sound, "user" with a
                // consonant). Guess from the spelling only when it gave none.
                if let (None, Some(first_char)) =
                    (contexts[i].future_vowel, next_word.chars().next())
                {
                    let first_lower = first_char.to_lowercase().next().unwrap();
                    if "aeiou".contains(first_lower) {
                        contexts[i].future_vowel = Some(true);
                    } else if first_char.is_alphabetic() {
                        contexts[i].future_vowel = Some(false);
                    }
                }

                if next_word.to_lowercase() == "to" {
                    contexts[i].future_to = true;
                }
            }

            // Process current token
            if tokens[i].phonemes.is_none() {
                let ps = self.phonemize_token(&word, &tag, stress, &contexts[i])?;
                tokens[i].phonemes = Some(ps);
            }

            // Update context for previous tokens based on current phonemes
            if i > 0 && tokens[i].phonemes.is_some() {
                // The lexicon also starts words with "ɐ" and "ɚ" ("about",
                // "around") and with the bare "e" and "o" of a diphthong.
                let vowels = "AIOQWYaiuæɑɒɔəɛɜɪʊʌᵻɐɚeo";
                let consonants = "bdfhjklmnpstvwzðŋɡɹɾʃʒʤʧθ";
                let phonemes = tokens[i].phonemes.as_ref().unwrap();
                for c in phonemes.chars() {
                    if vowels.contains(c) {
                        contexts[i - 1].future_vowel = Some(true);
                        break;
                    } else if consonants.contains(c) {
                        contexts[i - 1].future_vowel = Some(false);
                        break;
                    }
                }
            }
        }

        let result = tokens
            .iter()
            .map(|tk| tk.phonemes.as_ref().unwrap_or(&self.unk).clone() + &tk.whitespace)
            .collect::<String>();

        Ok((result, tokens))
    }

    /// Phonemes for one word that has none preset. Tries, in order: the
    /// lexicon, a hyphenated word (read in parts) or a number (spelled
    /// out; a comma list part by part), the language rules, the word without
    /// its accents ([`fold_accents`]), the fallback engine, then one
    /// character at a time. A lone character is kept as Kokoro punctuation
    /// or read as unknown.
    fn phonemize_token(
        &self,
        word: &str,
        tag: &str,
        stress: Option<f64>,
        ctx: &crate::lexicon::TokenContext,
    ) -> Result<String, G2PError> {
        // Use get_word which handles special cases, lookup, and stemming
        if let Some((ps, _)) = self.lexicon.get_word(word, tag, stress, Some(ctx)) {
            return Ok(ps);
        }

        if word.contains('-') && word.len() > 1 {
            // Handle hyphenated words like "twenty-one"
            let mut sub_ps = Vec::new();
            for part in word.split('-').filter(|s| !s.is_empty()) {
                let (p, _) = self.g2p(part)?;
                sub_ps.push(p);
            }
            return Ok(sub_ps.join(" "));
        } else if self.is_number(word) {
            let spoken = self.convert_number(word);
            if spoken != word {
                let (p, _) = self.g2p(&spoken)?;
                return Ok(p);
            }
        } else if is_comma_list(word) {
            // "1,2,3" is three numbers; the comma stays as the pause.
            let mut parts = Vec::new();
            for part in word.split(',') {
                parts.push(if part.is_empty() {
                    String::new()
                } else {
                    self.g2p(part)?.0
                });
            }
            return Ok(parts.join(" , "));
        }

        if let Some(ps) = self.rules.apply_rules(word, tag, &self.lexicon) {
            return Ok(ps);
        }

        // The lexicon has only plain letters: "café" reads as "cafe".
        let folded = fold_accents(word);
        if folded != word {
            return if word.chars().count() > 1 {
                self.phonemize_token(&folded, tag, stress, ctx)
            } else {
                Ok(self.g2p(&folded)?.0)
            };
        }

        if word.chars().count() > 1 {
            // Unknown multi-character word - use fallback
            if let Some(ref fallback) = self.fallback {
                return fallback.phonemize(word).map_err(G2PError::Fallback);
            }
            // No fallback available, try character-by-character
            let mut char_ps = Vec::new();
            for c in word.chars() {
                let (p, _) = self.g2p(&c.to_string())?;
                char_ps.push(p);
            }
            return Ok(char_ps.join(" "));
        }

        // Handle standard punctuation and symbols gracefully
        Ok(match word.chars().next() {
            Some(c) if c.is_ascii_punctuation() || "\u{2014}\u{2013}\u{2026}".contains(c) => {
                // Preserve the six punctuation marks Kokoro's vocab
                // encodes explicitly (vocab ids 1-6: ';:,.!?').
                // Downstream tokenizers map these to their own ids
                // and the synthesis model uses them as prosody cues
                // (sentence-end pause, clause breath, question
                // intonation). Anything else (em-dash, ellipsis,
                // parens, …) still collapses to a single space,
                // matching the prior whitespace fallback.
                if matches!(c, ';' | ':' | ',' | '.' | '!' | '?') {
                    c.to_string()
                } else {
                    " ".to_string()
                }
            }
            _ => self.unk.clone(),
        })
    }

    /// "step 8's task" reads "step eight's task": the number and its `'s`
    /// become one word (the apostrophe is not a subtoken, so the `s` was
    /// spelled as a letter, "eight ess"). A four digit year is left alone.
    fn join_number_possessives(
        &self,
        text: &str,
        tokens: &mut Vec<(MToken, std::ops::Range<usize>)>,
    ) {
        let mut i = 1;
        while i < tokens.len() {
            // A curly apostrophe is a token of its own; fold it into the gap.
            if i + 1 < tokens.len()
                && matches!(tokens[i].0.text.as_str(), "\u{2019}" | "\u{2018}")
                && tokens[i + 1].0.text == "s"
                && self.is_number(&tokens[i - 1].0.text)
            {
                tokens.remove(i);
            }
            let (prev, prev_span) = (&tokens[i - 1].0, tokens[i - 1].1.clone());
            let (cur, cur_span) = (&tokens[i].0, tokens[i].1.clone());
            let joined = cur.text == "s"
                && prev.phonemes.is_none()
                && cur.phonemes.is_none()
                && matches!(
                    text.get(prev_span.end..cur_span.start),
                    Some("'" | "\u{2019}")
                )
                && self.is_number(&prev.text)
                && !is_year(&prev.text);
            if joined {
                let spoken = self.convert_number(&prev.text);
                if spoken != prev.text {
                    tokens[i - 1].0.text = format!("{spoken}'s");
                    tokens[i - 1].1.end = cur_span.end;
                    tokens.remove(i);
                    continue;
                }
            }
            i += 1;
        }
    }

    fn is_number(&self, word: &str) -> bool {
        ungrouped(word).is_some_and(|n| n.parse::<i64>().is_ok())
    }

    fn convert_number(&self, word: &str) -> String {
        if let Some(val) = ungrouped(word).and_then(|n| n.parse::<i64>().ok()) {
            let n2w = match self.lexicon.lang {
                Language::EnglishUS => Num2Words::new(val),
            };
            if let Ok(spoken) = n2w.to_words() {
                return spoken;
            }
        }
        word.to_string()
    }
}

/// The number without its thousands commas: "1,024" is "1024". `None` when
/// the commas do not group thousands ("1,2,3", "10,20").
fn ungrouped(word: &str) -> Option<String> {
    if !word.contains(',') {
        return Some(word.to_string());
    }
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let mut groups = word.strip_prefix('-').unwrap_or(word).split(',');
    let first = groups.next().unwrap_or_default();
    let grouped = (1..=3).contains(&first.len())
        && digits(first)
        && groups.all(|g| g.len() == 3 && digits(g));
    grouped.then(|| word.replace(',', ""))
}

/// Numbers with commas between them that do not group thousands: "1,2,3",
/// but not "1,024", "1,234.5" or a comma alone.
fn is_comma_list(word: &str) -> bool {
    let whole = word.rsplit_once('.').map_or(word, |(w, _)| w);
    word.contains(',')
        && word.contains(|c: char| c.is_ascii_digit())
        && word
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b',' | b'.' | b'-'))
        && (!whole.contains(',') || ungrouped(whole).is_none())
}

/// Replaces accented Latin letters by their plain letters ("Malmö" is
/// "Malmo", "Bjørn" is "Bjorn") and an en or em dash by a space, so a word
/// the lexicon lacks can be looked up again. An accent written as a mark
/// of its own (macOS file names) goes. Other scripts stay.
fn fold_accents(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    for c in word.chars() {
        let lower = c.to_lowercase().next().unwrap_or(c);
        let plain = match lower {
            '\u{300}'..='\u{36F}' => continue,
            // The one capital whose small letter is plain already.
            'i' if c == 'İ' => "i",
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'ạ'..='ặ' => "a",
            'æ' => "ae",
            'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
            'ď' | 'đ' | 'ð' => "d",
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'ẹ'..='ệ' => "e",
            'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
            'ĥ' | 'ħ' => "h",
            'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' | 'ỉ'..='ị' => "i",
            'ĵ' => "j",
            'ķ' => "k",
            'ĺ' | 'ļ' | 'ľ' | 'ł' => "l",
            'ñ' | 'ń' | 'ņ' | 'ň' => "n",
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'ơ' | 'ọ'..='ợ' => {
                "o"
            }
            'œ' => "oe",
            'ŕ' | 'ŗ' | 'ř' => "r",
            'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => "s",
            'ß' => "ss",
            'ţ' | 'ť' | 'ț' => "t",
            'þ' => "th",
            'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'ư' | 'ụ'..='ự' => {
                "u"
            }
            'ŵ' => "w",
            'ý' | 'ÿ' | 'ŷ' | 'ỳ'..='ỹ' => "y",
            'ź' | 'ż' | 'ž' => "z",
            '\u{2014}' | '\u{2013}' => " ",
            _ => {
                out.push(c);
                continue;
            }
        };
        if c.is_uppercase() {
            let mut letters = plain.chars();
            out.extend(letters.next().map(|l| l.to_ascii_uppercase()));
            out.push_str(letters.as_str());
        } else {
            out.push_str(plain);
        }
    }
    // "ÆSIR" is "AESIR", not "AeSIR".
    if out != word && word.chars().count() > 1 && word == word.to_uppercase() {
        out = out.to_uppercase();
    }
    out
}

/// A four digit number that reads as a year ("1990").
fn is_year(word: &str) -> bool {
    word.len() == 4
        && word.bytes().all(|b| b.is_ascii_digit())
        && matches!(word.parse::<u32>(), Ok(1100..=2099))
}

/// Words before "content" that make it the adjective ("I am content",
/// "feels content", "not very content").
const CONTENT_ADJECTIVE_CUES: &[&str] = &[
    "am",
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "being",
    "i'm",
    "you're",
    "we're",
    "they're",
    "he's",
    "she's",
    "it's",
    "that's",
    "there's",
    "isn't",
    "aren't",
    "wasn't",
    "weren't",
    "feel",
    "feels",
    "felt",
    "feeling",
    "seem",
    "seems",
    "seemed",
    "remain",
    "remains",
    "stay",
    "stays",
    "look",
    "looks",
    "get",
    "gets",
    "got",
    "getting",
    "become",
    "becomes",
    "very",
    "so",
    "quite",
    "not",
    "n't",
    "more",
    "less",
    "too",
    "fairly",
    "rather",
    "pretty",
    "really",
    "perfectly",
    "fully",
    "completely",
    "entirely",
    "mostly",
    "just",
    "also",
    "still",
];

/// The tagger calls "content" an adjective in "the content action" and
/// Kokoro then said it like "feeling content" (owner's report 2026-10-17).
/// The noun is by far the common use in what Claude writes, so "content" is
/// the adjective only after a linking verb or an adverb that goes with one.
fn settle_content(tokens: &mut [MToken]) {
    for i in 0..tokens.len() {
        if !tokens[i].text.eq_ignore_ascii_case("content") {
            continue;
        }
        let adjective =
            i > 0 && CONTENT_ADJECTIVE_CUES.contains(&tokens[i - 1].text.to_lowercase().as_str());
        tokens[i].tag = if adjective { "JJ" } else { "NN" }.to_string();
    }
}

/// Words right before "live" that make it the adjective ("the live
/// stream", "is live", "go live").
const LIVE_ADJECTIVE_CUES: &[&str] = &[
    "a", "an", "the", "is", "are", "was", "were", "be", "been", "being", "it's", "go", "goes",
    "going", "went", "gone", "very", "more", "now", "still", "fully", "already",
];

/// Words earlier in the clause that make "live" the verb ("Where should the
/// plugin live?", "has to live", "we live").
const LIVE_VERB_CUES: &[&str] = &[
    "will", "would", "should", "shall", "can", "could", "may", "might", "must", "do", "does",
    "did", "to", "let", "i", "we", "you", "they", "who",
];

/// The tagger calls "live" an adjective in "Where should the Bitwarden
/// plugin live?" and Kokoro said it like a live concert (owner's report
/// 2026-10-28). Right after an article, a form of "be" or "go" it is the
/// adjective; otherwise a modal, "to" or a subject earlier in the clause
/// makes it the verb. "lives" after a noun or "it" is the verb ("the
/// config lives in").
fn settle_live(tokens: &mut [MToken]) {
    for i in 0..tokens.len() {
        let word = tokens[i].text.to_lowercase();
        if word != "live" && word != "lives" {
            continue;
        }
        let prev = (i > 0).then(|| tokens[i - 1].text.to_lowercase());
        if prev
            .as_deref()
            .is_some_and(|p| LIVE_ADJECTIVE_CUES.contains(&p))
        {
            tokens[i].tag = "JJ".to_string();
            continue;
        }
        if word == "lives" {
            // The verb after a noun or a pronoun subject ("the config
            // lives in"); "our lives" and "save lives" keep the noun.
            let subject = i > 0
                && (tokens[i - 1].tag.starts_with("NN")
                    || matches!(
                        prev.as_deref(),
                        Some("it" | "he" | "she" | "that" | "which" | "who" | "what")
                    ));
            if subject {
                tokens[i].tag = "VBZ".to_string();
            }
            continue;
        }
        let verb = tokens[..i]
            .iter()
            .rev()
            .take_while(|t| !t.text.chars().all(|c| c.is_ascii_punctuation()))
            .any(|t| LIVE_VERB_CUES.contains(&t.text.to_lowercase().as_str()));
        if verb {
            tokens[i].tag = "VB".to_string();
        }
    }
}

/// Words earlier in the clause that make "read" the present ("reed"): a
/// modal, "to", "let", "do".
const READ_PRESENT_CUES: &[&str] = &[
    "will",
    "would",
    "should",
    "shall",
    "can",
    "could",
    "may",
    "might",
    "must",
    "to",
    "let",
    "let's",
    "do",
    "does",
    "did",
    "don't",
    "doesn't",
    "didn't",
    "can't",
    "won't",
    "couldn't",
    "wouldn't",
    "shouldn't",
    "please",
];

/// Words earlier in the clause that make "read" the past ("red"): a form of
/// "have" or "be" ("I have read", "it is read", "can be read").
const READ_PAST_CUES: &[&str] = &[
    "have", "has", "had", "having", "i've", "we've", "you've", "they've", "is", "are", "was",
    "were", "be", "been", "being", "it's", "get", "gets", "got",
];

/// Words right after "read" that make it the noun or adjective "reed"
/// ("read access", "read-only").
const READ_NOUN_NEXT: &[&str] = &[
    "only",
    "access",
    "accesses",
    "permission",
    "permissions",
    "lock",
    "locks",
    "mode",
    "error",
    "errors",
    "speed",
    "speeds",
    "time",
    "times",
    "receipt",
    "receipts",
    "rate",
    "replica",
    "replicas",
    "scope",
    "scopes",
    "path",
    "side",
    "operation",
    "operations",
    "request",
    "requests",
    "call",
    "calls",
    "model",
    "query",
    "queries",
    "write",
];

/// Subjects that make a bare "read" the past: "I read the file" (what
/// Claude writes after it did something), "it read" ("it reads" is the
/// present).
const READ_PAST_SUBJECTS: &[&str] = &["i", "we", "he", "she", "it", "they", "claude"];

/// The tagger guesses "read" from the words around it and got clear cases
/// wrong (owner's report 2026-11-14): "I'll read it" and "read-only" were
/// said "red", "I just read the config" "reed". The nearest cue earlier in
/// the clause decides (a modal or "to": present; "have" or "be": past),
/// then the word after it ("read access"), then a subject right before it
/// (adverbs skipped): "I read" is the past. Otherwise the tagger stays.
fn settle_read(tokens: &mut [MToken]) {
    let lower = |t: &MToken| t.text.to_lowercase().replace('\u{2019}', "'");
    for i in 0..tokens.len() {
        if lower(&tokens[i]) != "read" {
            continue;
        }
        let next = tokens.get(i + 1).map(lower);
        let next2 = tokens.get(i + 2).map(lower);
        let hyphen_only = next.as_deref() == Some("-")
            && matches!(next2.as_deref(), Some("only" | "write" | "ahead"));
        let noun_next = hyphen_only || next.as_deref().is_some_and(|n| READ_NOUN_NEXT.contains(&n));
        let mut cue = None;
        for t in tokens[..i].iter().rev() {
            let w = lower(t);
            if w.chars().all(|c| c.is_ascii_punctuation()) {
                break;
            }
            if READ_PRESENT_CUES.contains(&w.as_str()) || w.ends_with("'ll") {
                cue = Some("VB");
                break;
            }
            if READ_PAST_CUES.contains(&w.as_str()) {
                cue = Some("VBN");
                break;
            }
        }
        // "the read failed", "a read": the noun.
        let article = i > 0 && matches!(lower(&tokens[i - 1]).as_str(), "a" | "an" | "the");
        let subject = tokens[..i]
            .iter()
            .rev()
            .find(|t| !t.tag.starts_with("RB"))
            .is_some_and(|t| READ_PAST_SUBJECTS.contains(&lower(t).as_str()));
        let tag = if noun_next || article {
            "VB"
        } else if let Some(c) = cue {
            c
        } else if subject {
            "VBD"
        } else {
            continue;
        };
        tokens[i].tag = tag.to_string();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestFallback;

    impl Fallback for TestFallback {
        fn phonemize(&self, word: &str) -> Result<String, FallbackError> {
            assert_eq!(word, "qzxwv");
            Ok("test-phonemes".to_string())
        }
    }

    #[test]
    fn test_g2p_basic() {
        let g2p = G2P::new(Language::EnglishUS);
        let (phonemes, _) = g2p.g2p("Hello, world!").unwrap();
        println!("Phonemes: {}", phonemes);
        assert!(!phonemes.contains("❓"));
    }

    #[test]
    fn test_with_fallback_uses_injected_fallback_for_oov_word() {
        let g2p = G2P::with_fallback(Language::EnglishUS, Some(Box::new(TestFallback)));

        let (phonemes, tokens) = g2p.g2p("qzxwv").unwrap();

        assert_eq!(phonemes.trim(), "test-phonemes");
        assert_eq!(tokens[0].phonemes.as_deref(), Some("test-phonemes"));
    }

    // Tests for `[text](feature)` markdown-link parsing: see
    // misaki/en.py::Lexicon.preprocess for the reference implementation.

    #[test]
    fn test_preprocess_links_strips_markup() {
        let g2p = G2P::new(Language::EnglishUS);
        let (stripped, markers) = g2p.preprocess_links("say [hello](+2) please");
        assert_eq!(stripped, "say hello please");
        assert_eq!(markers.len(), 1);
        let m = &markers[0];
        assert_eq!(&stripped[m.byte_start..m.byte_end], "hello");
        match m.feature {
            LinkFeature::Stress(n) => assert!((n - 2.0).abs() < f64::EPSILON),
            _ => panic!("expected Stress, got {:?}", m.feature),
        }
    }

    #[test]
    fn test_preprocess_links_parses_features() {
        // Integer stress: signed and unsigned.
        assert!(matches!(parse_link_feature("+2"), Some(LinkFeature::Stress(n)) if n == 2.0));
        assert!(matches!(parse_link_feature("-1"), Some(LinkFeature::Stress(n)) if n == -1.0));
        assert!(matches!(parse_link_feature("2"),  Some(LinkFeature::Stress(n)) if n == 2.0));
        // Half stress: only these three literals are accepted upstream.
        assert!(matches!(parse_link_feature("0.5"),  Some(LinkFeature::Stress(n)) if n == 0.5));
        assert!(matches!(parse_link_feature("+0.5"), Some(LinkFeature::Stress(n)) if n == 0.5));
        assert!(matches!(parse_link_feature("-0.5"), Some(LinkFeature::Stress(n)) if n == -0.5));
        // Phoneme override.
        assert!(
            matches!(parse_link_feature("/həˈloʊ/"), Some(LinkFeature::Phonemes(ref p)) if p == "həˈloʊ")
        );
        // Num flags.
        assert!(
            matches!(parse_link_feature("#cardinal#"), Some(LinkFeature::NumFlags(ref f)) if f == "cardinal")
        );
        // Anything else → None, matching the upstream `else: f = None` branch.
        assert!(parse_link_feature("").is_none());
        assert!(parse_link_feature("=").is_none());
        assert!(parse_link_feature("doctor").is_none());
        assert!(parse_link_feature("2.5").is_none());
        assert!(parse_link_feature("/foo").is_none());
        assert!(parse_link_feature("foo/").is_none());
    }

    #[test]
    fn test_link_stress_promotes() {
        // `[hello](+2)` should phonemize successfully and emit primary stress.
        let g2p = G2P::new(Language::EnglishUS);
        let (boosted, _) = g2p.g2p("[hello](+2)").unwrap();
        assert!(!boosted.contains("❓"), "boosted output: '{}'", boosted);
        assert!(
            boosted.contains('ˈ'),
            "boosted output missing primary stress: '{}'",
            boosted
        );
    }

    #[test]
    fn test_link_stress_strips() {
        // `(-2)` strips all stress marks via Lexicon::apply_stress.
        let g2p = G2P::new(Language::EnglishUS);
        let (stripped, _) = g2p.g2p("[hello](-2)").unwrap();
        assert!(!stripped.contains("❓"));
        assert!(
            !stripped.contains('ˈ') && !stripped.contains('ˌ'),
            "expected no stress marks, got: '{}'",
            stripped
        );
    }

    #[test]
    fn test_link_phoneme_override() {
        // `/.../` content is emitted verbatim, bypassing the lexicon.
        let g2p = G2P::new(Language::EnglishUS);
        let (out, _) = g2p.g2p("[xyzzy](/həˈloʊ/)").unwrap();
        assert!(
            out.contains("həˈloʊ"),
            "phoneme override missing: '{}'",
            out
        );
        assert!(!out.contains("❓"), "got unknown marker: '{}'", out);
    }

    #[test]
    fn test_link_num_flags_sets_field() {
        // `#flag#` markers don't affect phonemes today (the number-spelling
        // logic that reads `num_flags` isn't ported yet), but the field must
        // be set on the token so a future port can consume it.
        let g2p = G2P::new(Language::EnglishUS);
        let (_, tokens) = g2p.g2p("[5](#cardinal#)").unwrap();
        let tagged: Vec<_> = tokens
            .iter()
            .filter(|t| !t.underscore().num_flags.is_empty())
            .collect();
        assert_eq!(tagged.len(), 1, "expected one token with num_flags set");
        assert_eq!(tagged[0].underscore().num_flags, "cardinal");
    }

    #[test]
    fn test_link_unknown_feature_is_dropped() {
        // `=` and bare words must not parse: they fall through to None and
        // the marker is silently ignored, matching upstream behaviour.
        let g2p = G2P::new(Language::EnglishUS);
        let (stripped, markers) = g2p.preprocess_links("say [hello](=) please");
        assert_eq!(stripped, "say hello please");
        assert!(markers.is_empty(), "unknown feature should yield no marker");
    }

    /// No espeak: "eBook" is OOV, so we get the unknown marker or letter spelling.
    #[test]
    fn test_ebook_without_espeak() {
        let g2p = G2P::new(Language::EnglishUS);
        let (phonemes, _) = g2p.g2p("eBook").unwrap();
        // No fallback: either ❓ for unknown or character-by-character spelling
        assert!(
            phonemes.contains("❓") || phonemes.contains("ˈi") || phonemes.contains("b"),
            "without espeak: 'eBook' should show unknown or spelled form, got: {}",
            phonemes
        );
        println!("eBook (without espeak): {}", phonemes);
    }

    #[test]
    fn test_english_abbreviations() {
        let g2p = G2P::new(Language::EnglishUS);
        let cases = vec![
            "I'll",
            "I've",
            "it's",
            "he's",
            "she's",
            "we're",
            "they're",
            "isn't",
            "aren't",
            "wasn't",
            "weren't",
            "don't",
            "doesn't",
            "didn't",
            "can't",
            "couldn't",
            "shouldn't",
            "wouldn't",
            "won't",
            "hasn't",
            "haven't",
            "hadn't",
            "let's",
            "that's",
            "what's",
            "who's",
            "here's",
            "there's",
            "where's",
            "how's",
        ];
        for text in cases {
            let (p, _) = g2p.g2p(text).unwrap();
            println!("'{}' -> '{}'", text, p);
            assert!(!p.contains("❓"), "Failed for '{}'", text);
        }
    }

    #[test]
    fn test_casing_and_special_chars() {
        let g2p = G2P::new(Language::EnglishUS);

        // Test 1: All caps with suffix
        let (playing, _) = g2p.g2p("PLAYING").unwrap();
        println!("PLAYING: {}", playing);
        assert!(
            !playing.contains("❓"),
            "PLAYING should be resolved, got: {}",
            playing
        );

        // Test 2: Contractions
        let (ive, _) = g2p.g2p("I've").unwrap();
        println!("I've: {}", ive);
        assert!(!ive.contains("❓"), "I've should be resolved, got: {}", ive);

        // Test 3: Dashes
        // em-dash: (U+2014) and hyphen -
        let (dash, _) = g2p.g2p("word - word: word").unwrap();
        println!("Dash: {}", dash);
        assert!(
            !dash.contains("❓"),
            "Dashes should be handled gracefully, got: {}",
            dash
        );
    }

    #[test]
    fn test_kokoros_basic() {
        let g2p = G2P::new(Language::EnglishUS);
        let cases = vec![
            "hello",
            "world",
            "the quick brown fox",
            "testing phonemization",
            "Hello, world!",
            "123",
            "restriction",
            "restrictions",
            "",
        ];
        for text in cases {
            let (p, _) = g2p.g2p(text).unwrap();
            println!("'{}' -> '{}'", text, p);
            if !text.is_empty() {
                assert!(!p.is_empty(), "Failed for '{}'", text);
            }
        }
    }

    #[test]
    fn test_kokoros_numbers() {
        let g2p = G2P::new(Language::EnglishUS);
        let cases = vec![
            "CHAPTER XIV",
            "CHAPTER 14",
            "CHAPTER 123",
            "I have 5 apples and 42 oranges",
            "The year 2024",
            "1234567890",
            "CHAPTER I",
            "CHAPTER II",
            "CHAPTER III",
            "CHAPTER IV",
            "CHAPTER V",
            "CHAPTER X",
            "CHAPTER XX",
            "CHAPTER XXX",
            "In 2024, CHAPTER XIV had 42 pages.",
            "The price is $123.45",
            "Temperature: -5°C",
            "Score: 100%",
            "Version 2.0",
            "3.14159",
        ];
        for text in cases {
            let (p, _) = g2p.g2p(text).unwrap();
            println!("'{}' -> '{}'", text, p);
            assert!(!p.is_empty(), "Failed for '{}'", text);
        }
    }

    #[test]
    fn test_kokoros_utf8_and_special() {
        let g2p = G2P::new(Language::EnglishUS);
        let cases = vec![
            "café",
            "naïve",
            "résumé",
            "Zürich",
            "São Paulo",
            "Müller",
            "北京",
            "こんにちは",
            "Здравствуй",
            "مرحبا",
            "🎉🎊🎈",
            // Control chars
            "\x00\x01\x02",
            // Mixed scripts
            "Hello 世界",
            "123中文",
            "English123中文",
            // Zero-width characters
            "hello\u{200B}world", // zero-width space
            "hello\u{200C}world", // zero-width non-joiner
            "hello\u{200D}world", // zero-width joiner
            // Combining characters
            "caf\u{00E9}",  // é as combining character
            "na\u{00EF}ve", // ï as combining character
        ];
        for text in cases {
            let (p, _) = g2p.g2p(text).unwrap();
            println!("'{}' -> '{}'", text, p);
            // Some might be empty/unknown depending on handling, but shouldn't crash
        }
    }

    #[test]
    fn test_kokoros_punctuation() {
        let g2p = G2P::new(Language::EnglishUS);
        let cases = vec![
            "Hello\u{2014}world", // em dash
            "Hello–world",        // en dash
            "Hello…world",        // ellipsis
            "\"quoted text\"",
            "'single quotes'",
            "«French quotes»",
            "„German quotes„",
            "「Japanese quotes」",
            "Dr. Smith",
            "Mr. Jones",
            "Mrs. Brown",
            "Ms. Davis",
            "etc.",
            "U.S.A.",
            "Ph.D.",
            "A.I.",
            "NASA",
            "FBI",
            "   ",
            "\n\n",
            "\t\t",
            "\r\n",
        ];
        for text in cases {
            let (p, _) = g2p.g2p(text).unwrap();
            println!("'{}' -> '{}'", text, p);
        }
    }

    #[test]
    fn test_kokoros_punctuation_preserved() {
        // Kokoro's vocab encodes ";:,.!?" as distinct token ids (1-6).
        // G2P must emit each character literally in the phoneme stream so
        // downstream tokenizers can map them; collapsing to space loses the
        // sentence-end / clause-breath / question-intonation cues the
        // synthesis model relies on. Other ASCII punctuation (parens,
        // dashes, ellipsis, …) keeps the prior single-space fallback.
        let g2p = G2P::new(Language::EnglishUS);

        let (phonemes, _) = g2p.g2p("Hello, world.").unwrap();
        assert!(phonemes.contains(','), "comma dropped: {phonemes:?}");
        assert!(phonemes.contains('.'), "period dropped: {phonemes:?}");

        for c in [';', ':', '!', '?'] {
            let input = format!("test {c}");
            let (out, _) = g2p.g2p(&input).unwrap();
            assert!(out.contains(c), "{c:?} dropped: {out:?}");
        }

        // Non-vocab ASCII punctuation should still collapse to space.
        let (out, _) = g2p.g2p("hello (world)").unwrap();
        assert!(!out.contains('('), "( unexpectedly preserved: {out:?}");
        assert!(!out.contains(')'), ") unexpectedly preserved: {out:?}");
    }

    #[test]
    fn test_kokoros_long_text() {
        let g2p = G2P::new(Language::EnglishUS);
        // Reduced to 100 to check if it crashes
        let long_text = "a".repeat(1000);
        let (p, _) = g2p.g2p(&long_text).unwrap();
        assert!(!p.is_empty());
    }
}
