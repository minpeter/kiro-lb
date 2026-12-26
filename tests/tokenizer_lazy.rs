use kiro_lb::tokenizer;

#[test]
fn warm_up_loads_cl100k_only_and_defers_o200k_until_needed() {
    assert!(!tokenizer::is_o200k_loaded());
    tokenizer::warm_up();
    assert!(
        !tokenizer::is_o200k_loaded(),
        "warm_up must leave o200k_base lazy until an o200k model is requested"
    );
    assert_eq!(
        tokenizer::count_tokens("Hello, world!", true, Some("claude-opus-5")),
        4
    );
    assert!(!tokenizer::is_o200k_loaded());

    assert_eq!(
        tokenizer::count_tokens("Hello, world!", true, Some("gpt-5")),
        4
    );
    assert!(
        tokenizer::is_o200k_loaded(),
        "counting for a GPT model must lazily load o200k_base"
    );
}
