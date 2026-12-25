//! A number with a scale letter or a CSS unit written against it: "1.5M" is
//! "one point five million". Before 2026-12-24 Kokoro said only the letter.
use sonara_core::pronounce::pronounce;

#[test]
fn a_scale_letter_after_a_number_is_said_as_a_word() {
    for (text, said) in [
        ("1.5M parameters", "one point five million parameters"),
        ("3.5k stars", "three point five thousand stars"),
        ("10k rows", "ten thousand rows"),
        ("10-20k rows", "ten to twenty thousand rows"),
        ("4-8k rows", "four to eight thousand rows"),
        ("10k-20k rows", "ten thousand to twenty thousand rows"),
        (
            "900k-1.2M rows",
            "nine hundred thousand to one point two million rows",
        ),
        ("2bn users", "two billion users"),
        ("1,5M rows", "one point five million rows"),
        (
            "1.5K-10K rows",
            "one point five thousand to ten thousand rows",
        ),
        (
            "900K-1.2M rows",
            "nine hundred thousand to one point two million rows",
        ),
        (
            "from 0.5B-72B",
            "from zero point five billion to seventy two billion",
        ),
        ("1.2B tokens", "one point two billion tokens"),
        ("1.5K.", "one point five thousand."),
    ] {
        assert_eq!(pronounce(text), said, "{text}");
    }
}

#[test]
fn a_letter_that_names_something_after_a_whole_number_is_left_alone() {
    // Screen sizes, model sizes, list labels and words of their own.
    for text in [
        "a 4K monitor",
        "a 4k video",
        "a 7B model",
        "step 2B",
        "my 401k",
        "from 7B-70B",
        "We run Qwen 2.5-7B locally",
        "We run Llama 3-8B locally",
    ] {
        let said = pronounce(text);
        for scale in ["thousand", "billion"] {
            assert!(!said.contains(scale), "{text}: {said}");
        }
    }
    assert!(!pronounce("row 5 M is empty").contains("million"));
    assert_eq!(
        pronounce("5 MB and 3 km"),
        "five megabytes and three kilometres"
    );
}

#[test]
fn a_model_name_before_a_version_and_a_size_is_no_range_wherever_it_stands() {
    // At the start of a sentence, after a colon and in lowercase too.
    for text in [
        "Llama 3-8B runs locally.",
        "Model: Llama 3-8B.",
        "It works. Qwen 2.5-7B is fast.",
        "run qwen 2.5-7B",
        "Gemma 3-270M runs locally.",
        "run gemma 3-270M",
        "run smollm 2-360M locally",
        "GPT 3.5-16K",
    ] {
        let said = pronounce(text);
        for word in [" to ", "thousand", "million", "billion"] {
            assert!(!said.contains(word), "{text}: {said}");
        }
    }
}

#[test]
fn a_range_with_a_scale_after_a_range_word_says_to() {
    for (text, said) in [
        (
            "Models from 3-8B parameters",
            "Models from three to eight billion parameters",
        ),
        ("About 10-20K rows", "About ten to twenty thousand rows"),
        ("Expect 10-20k rows", "Expect ten to twenty thousand rows"),
        ("it gained 1-2M users", "it gained one to two million users"),
        ("Rows: 3-8B", "Rows: three to eight billion"),
        (
            "handles 50-100K rows",
            "handles fifty to one hundred thousand rows",
        ),
        (
            "Processed 10-20k rows.",
            "Processed ten to twenty thousand rows.",
        ),
        ("Added 1-2M rows.", "Added one to two million rows."),
        (
            "Generates 5-10k tokens per run",
            "Generates five to ten thousand tokens per run",
        ),
        (
            "supports 7-70B models",
            "supports seven to seventy billion models",
        ),
        (
            "from 3-270M rows",
            "from three to two hundred and seventy million rows",
        ),
    ] {
        assert_eq!(pronounce(text), said, "{text}");
    }
}

#[test]
fn a_scale_range_without_a_range_word_before_it_still_says_to() {
    for (text, said) in [
        // Two digits at both ends of a K range are no version.
        (
            "Streams 10-20K tokens",
            "Streams ten to twenty thousand tokens",
        ),
        (
            "we store 10-20k rows",
            "we store ten to twenty thousand rows",
        ),
        // An M range is a name only with a much larger second number.
        ("we store 1-2M rows", "we store one to two million rows"),
        ("we store 1-10M rows", "we store one to ten million rows"),
        ("we store 1-20M rows", "we store one to twenty million rows"),
        (
            "we store 50-900M rows",
            "we store fifty to nine hundred million rows",
        ),
    ] {
        assert_eq!(pronounce(text), said, "{text}");
    }
}

#[test]
fn css_units_are_read_after_their_number() {
    assert_eq!(pronounce("2.5rem"), "two point five rem");
    assert_eq!(pronounce("1.5em"), "one point five em");
    assert_eq!(pronounce("80vh by 50vw"), "eighty V H by fifty V W");
}
