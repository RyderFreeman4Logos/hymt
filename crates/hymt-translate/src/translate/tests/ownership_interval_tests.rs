use super::*;
use std::cell::Cell;

thread_local! {
    static VISITS: Cell<[usize; 5]> = const { Cell::new([0; 5]) };
}

pub(in super::super) fn visit(kind: usize) {
    VISITS.with(|counts| {
        let mut next = counts.get();
        next[kind] += 1;
        counts.set(next);
    });
}

fn counted<T>(run: impl FnOnce() -> T) -> (T, [usize; 5]) {
    VISITS.with(|counts| counts.set([0; 5]));
    let result = run();
    (result, VISITS.with(Cell::get))
}

fn contextual_label_fixture_segmenter() -> Segmenter {
    let tokenizer = temp_path("contextual-label-tokenizer.json");
    std::fs::write(
        &tokenizer,
        r#"{"version":"1.0","truncation":null,"padding":null,"added_tokens":[],"normalizer":null,"pre_tokenizer":{"type":"Whitespace"},"post_processor":null,"decoder":null,"model":{"type":"WordLevel","vocab":{"[UNK]":0},"unk_token":"[UNK]"}}"#,
    )
    .unwrap();
    Segmenter::new(Some(tokenizer)).unwrap()
}

#[test]
fn oversized_italic_prose_keeps_words_in_their_sentences() {
    let config = make_protected_block_config("http://127.0.0.1:9/v1");
    let segmenter = contextual_label_fixture_segmenter();
    let battery = "The meter displays the remaining *charge*.";
    let court = "The court dismissed the criminal _charge_.";
    let adjacent = "The meter shows *net* *charge*.";
    let source = format!("{battery} {court} {adjacent} ").repeat(80);
    let plan = plan_translation(
        &source,
        "zh",
        &config,
        &segmenter,
        &TemplateType::Default,
        &PromptOpts::default(),
    )
    .unwrap();
    assert_eq!(plan.reconstruct(&plan.segments), source);
    assert!(plan.segment_count() > 1);
    for sentence in [battery, court, adjacent] {
        assert_eq!(
            plan.segments
                .iter()
                .map(|s| s.matches(sentence).count())
                .sum::<usize>(),
            80
        );
    }
    assert!(plan
        .segments
        .iter()
        .all(|s| segmenter.count_tokens(s) <= 384));
}

#[test]
fn long_sentences_do_not_isolate_later_italics() {
    let config = make_protected_block_config("http://127.0.0.1:9/v1");
    let segmenter = contextual_label_fixture_segmenter();
    for first in ["Read the term ", "Read the *term* "] {
        let source = format!(
            "{first}{}today. The battery has *charge*.",
            "and continue ".repeat(280)
        );
        let plan = plan_translation(
            &source,
            "zh",
            &config,
            &segmenter,
            &TemplateType::Default,
            &PromptOpts::default(),
        )
        .unwrap();
        assert_eq!(plan.reconstruct(&plan.segments), source);
        assert!(plan
            .segments
            .last()
            .unwrap()
            .ends_with("The battery has *charge*."));
    }
}

#[test]
fn packing_later_italics_preserves_a_hard_break_in_a_split_span() {
    let source = format!(
        "Read {}*hot  \nswap* parts.  \n*Battery* has charge.",
        "more ".repeat(450)
    );
    let plan = plan_translation(
        &source,
        "zh",
        &make_protected_block_config("http://127.0.0.1:9/v1"),
        &contextual_label_fixture_segmenter(),
        &TemplateType::Default,
        &PromptOpts::default(),
    )
    .unwrap();
    assert_eq!(plan.reconstruct(&plan.segments), source);
    assert!(plan
        .segments
        .last()
        .unwrap()
        .ends_with("*Battery* has charge."));
    let replies = vec!["X".to_owned(); plan.segments.len()];
    let output = plan.reconstruct(&replies);
    assert!(output.ends_with("  \nX"), "{output:?}");
    assert!(output.contains("*X  \nX*"), "{output:?}");
}

#[test]
fn tiny_source_cap_can_still_copy_the_italic_flanks() {
    let source = "A.\u{3000}*B* C.";
    let config = make_protected_block_config("http://127.0.0.1:9/v1");
    let segmenter = Segmenter::byte_counting();
    let opts = PromptOpts::default();
    let budget = FinalRequestBudgetOptions {
        target_lang: "zh",
        template: &TemplateType::Default,
        prompt_opts: &opts,
        config: &config,
        segmenter: &segmenter,
        profile: ModelProfile::Generic,
        input_capacity: 512,
    };
    let mut document = plan_document_translation(
        source,
        "zh",
        effective_document_translation_policy(&opts, &config),
    );
    let (parts, _, groups, _) = segment_document_plan(
        &mut document,
        &segmenter,
        1,
        &mut BTreeSet::new(),
        Some(&budget),
    )
    .unwrap();
    assert_eq!(parts.concat(), "A.BC.");
    assert_eq!(
        reconstruct_section_groups(&document, &groups, &parts, &parts),
        source
    );
}

#[test]
fn context_budget_skips_ineligible_markup() {
    let config = make_protected_block_config("http://127.0.0.1:9/v1");
    let segmenter = contextual_label_fixture_segmenter();
    let opts = PromptOpts::default();
    let budget = FinalRequestBudgetOptions {
        target_lang: "zh",
        template: &TemplateType::Default,
        prompt_opts: &opts,
        config: &config,
        segmenter: &segmenter,
        profile: ModelProfile::HyMt3_7b,
        input_capacity: 512,
    };
    let padding = "This sentence fills the source budget. ".repeat(40);
    let long_clause = "additional details ".repeat(100);
    let long_sentence = format!("*signal* after {long_clause}");
    for (markup, expected) in [
        ("**signal**", 0),
        ("[signal](/target)", 1),
        ("*signal*", 0), // Packed as complete sentences.
        ("_signal_ with `code`", 1),
        (long_sentence.as_str(), 1),
    ] {
        let source = format!("{padding}Read the latest {markup}.");
        let mut document = plan_document_translation(
            &source,
            "zh",
            effective_document_translation_policy(&opts, &config),
        );
        assert!(segmenter.count_tokens(&source) > 128);
        let (prompts, visits) = counted(|| {
            split_oversized_protected_blocks(
                &mut document,
                &segmenter,
                128,
                &mut BTreeSet::new(),
                Some(&budget),
            )
            .unwrap()
        });
        assert_eq!(visits[4], expected, "{markup}");
        assert_eq!(prompts.len(), expected, "{markup}");
    }
}

#[test]
fn link_is_already_isolated_when_retry_reserve_exceeds_the_prompt_budget() {
    let source = "The battery meter reads the remaining [charge](https://example.test/a-b-c-d-e-f-g-h-i-j-k).\n";
    let config = make_protected_block_config("http://127.0.0.1:9/v1");
    let opts = PromptOpts::default();
    let template = TemplateType::Default;
    let segmenter = contextual_label_fixture_segmenter();
    let profile = ModelProfile::HyMt3_7b;
    let exact_count = |prompt: &str| count_final_request(profile, &segmenter, prompt, false).tokens;
    let initial = build_prompt(source, "zh", &template, &opts).unwrap();
    let retry = prompt_for_budget(source, "zh", &template, &opts, &config).unwrap();
    assert!(retry.contains("https://example.test/a-b-c-d-e-f-g-h-i-j-k"));
    let input_capacity = exact_count(&retry) - 1;
    assert!(exact_count(&initial) <= input_capacity);
    assert!(input_capacity < exact_count(&retry));
    let overhead = prompt_for_budget("", "zh", &template, &opts, &config).unwrap();
    let source_cap = input_capacity - exact_count(&overhead);
    assert!(segmenter.count_tokens(source) <= source_cap);
    let options = FinalRequestBudgetOptions {
        target_lang: "zh",
        template: &template,
        prompt_opts: &opts,
        config: &config,
        segmenter: &segmenter,
        profile,
        input_capacity,
    };
    let mut document = plan_document_translation(
        source,
        "zh",
        effective_document_translation_policy(&opts, &config),
    );
    let mut coherent = coherent_paragraph_sections(&document, &options, source_cap, false).unwrap();
    assert!(coherent.is_empty());
    let (segments, indexes, groups, prompts) = segment_document_plan(
        &mut document,
        &segmenter,
        source_cap,
        &mut coherent,
        Some(&options),
    )
    .unwrap();
    assert!(segments.iter().any(|segment| segment == "charge"));
    let mut fitted =
        fit_segments_to_final_request_budget(segments, indexes, groups, &options).unwrap();
    let prepared = admit_link_prompts(&mut fitted, &document, prompts, &options);
    let (index, prompt) = prepared.iter().next().unwrap();
    assert_eq!(prepared.len(), 1);
    assert_eq!(fitted.segments[*index], "charge");
    assert!(prompt.contains("The battery meter reads the remaining 〔待翻译片段〕."));
    assert!(!prompt.contains("example.test"));
    assert!(fitted.segment_input_tokens[*index] <= input_capacity);
}

#[tokio::test]
async fn isolated_over_budget_link_labels_get_context_without_changing_the_plan() {
    check_isolated_context(
        "",
        "[charge](/battery \"Battery title\")",
        "[charge](/appeals \"Appeals title\")",
    )
    .await;
}

#[tokio::test]
async fn isolated_italic_words_get_context_and_distinct_cache_keys() {
    check_isolated_context("`code`. ", "*charge*", "_charge_").await;
}

async fn check_isolated_context(prefix: &str, battery: &str, court: &str) {
    const CONTROL: &str = "Read [the report](/report) before **the next review**.\n";
    const FIRST: &str = "The battery meter reads the remaining 〔待翻译片段〕.";
    const SECOND: &str = "The prosecutor amended the criminal 〔待翻译片段〕.";
    const REPLY: &str = "电量";
    let padding = "This complete sentence adds source tokens for the oversize test. ".repeat(72);
    let source = format!(
        "{prefix}{padding}The battery meter reads the remaining {battery}.\n\n\
         {prefix}{padding}The prosecutor amended the criminal {court}.\n\n\
         {padding}Literal markers 〖待翻译文本〗, 〖背景信息〗 and 〔待翻译片段〕 are near [context](/collision).\n\n\
         {padding}The raw address https://example.test/private is near [opaque](/url-control).\n\n\
         {CONTROL}\n\n\
         > {padding}The meter reads the remaining [quoted charge](/quoted).\n\n\
         # {padding}\nThis short paragraph calls it a [short charge](/short).\n\n\
         Status | Meaning\n--- | ---\nMeter | {padding}The meter reads [table charge](/table).\n\n\
         {padding}The formula $x$ is near a [math charge](/math).\n\n\
         {padding}Read [the reference][spec] before checking the [ref charge](/ref).\n\n\
         [spec]: /spec\n"
    );
    let server = start_capturing_mock_server(vec![
        MockResponse::Json(REPLY.to_owned()),
        MockResponse::Sse(vec![REPLY.to_owned()]),
    ])
    .await;
    let config = make_protected_block_config(&server.endpoint_url);
    let opts = PromptOpts::default();
    let template = TemplateType::Default;
    let segmenter = contextual_label_fixture_segmenter();
    let mut baseline =
        plan_translation(&source, "zh", &config, &segmenter, &template, &opts).unwrap();
    assert!(baseline.prepared_link_prompts.is_empty());
    let plain_hashes = baseline.segment_cache_hashes();
    let mut document = plan_document_translation(
        &source,
        "zh",
        effective_document_translation_policy(&opts, &config),
    );
    let options = FinalRequestBudgetOptions {
        target_lang: "zh",
        template: &template,
        prompt_opts: &opts,
        config: &config,
        segmenter: &segmenter,
        profile: ModelProfile::HyMt3_7b,
        input_capacity: baseline.token_budget.input_capacity_tokens,
    };
    let source_cap = baseline.available_source_tokens;
    let mut coherent = coherent_paragraph_sections(&document, &options, source_cap, false).unwrap();
    let (segments, indexes, groups, prompts) = segment_document_plan(
        &mut document,
        &segmenter,
        source_cap,
        &mut coherent,
        Some(&options),
    )
    .unwrap();
    let mut fitted =
        fit_segments_to_final_request_budget(segments, indexes, groups, &options).unwrap();
    assert_eq!(fitted.segments, baseline.segments);
    assert_eq!(fitted.groups, baseline.segment_section_groups);
    assert_eq!(baseline.reconstruct(&baseline.segments), source);
    assert!(fitted.segments.iter().any(|segment| segment == CONTROL));
    assert!(fitted.segments.iter().any(|segment| segment == "context"));
    assert!(fitted.segments.iter().any(|segment| segment == "opaque"));
    assert!(fitted
        .segments
        .iter()
        .any(|segment| segment == "quoted charge"));
    assert!(fitted
        .segments
        .iter()
        .any(|segment| segment == "short charge"));
    for label in ["table charge", "math charge", "ref charge"] {
        assert!(fitted.segments.iter().any(|segment| segment == label));
    }
    assert!(admit_link_prompts(
        &mut fitted,
        &document,
        prompts.clone(),
        &FinalRequestBudgetOptions {
            input_capacity: 1,
            ..options
        },
    )
    .is_empty());
    let prepared = admit_link_prompts(&mut fitted, &document, prompts, &options);
    let indices = fitted
        .segments
        .iter()
        .enumerate()
        .filter_map(|(index, segment)| (segment == "charge").then_some(index))
        .collect::<Vec<_>>();
    let [first, second] = indices.as_slice() else {
        panic!(
            "expected two already isolated charges: {:?}",
            fitted.segments
        );
    };
    assert_eq!(
        prepared.len(),
        2,
        "unexpected contextual labels: {:?}",
        prepared
            .keys()
            .map(|index| &fitted.segments[*index])
            .collect::<Vec<_>>()
    );
    let expected = |background: &str| {
        format!("〖背景信息〗\n{background}\n请结合背景信息将以下文本翻译为中文。只输出待翻译文本的译文。\n〖待翻译文本〗\ncharge")
    };
    assert_eq!(prepared[first], expected(FIRST));
    assert_eq!(prepared[second], expected(SECOND));
    let client = TranslationClient::new(config.clone()).unwrap();
    let baseline_digest =
        offline_replay::request_plan_digest(&baseline, "zh", &template, &opts, &client).unwrap();
    baseline.prepared_link_prompts = prepared;
    assert_ne!(
        offline_replay::request_plan_digest(&baseline, "zh", &template, &opts, &client).unwrap(),
        baseline_digest
    );
    let contextual_hashes = baseline.segment_cache_hashes();
    assert_ne!(contextual_hashes[*first], contextual_hashes[*second]);
    for (index, hash) in contextual_hashes.iter().enumerate() {
        assert_eq!(
            hash == &plain_hashes[index],
            index != *first && index != *second
        );
    }
    let request = || SegmentTranslateRequest {
        index: *first,
        client: &client,
        segment: &baseline.segments[*first],
        prepared_prompt: baseline.prepared_prompt(*first),
        target_lang: "zh",
        template: &template,
        opts: &opts,
        config: &config,
    };
    assert_eq!(
        translate_segment_with_completeness(request())
            .await
            .unwrap()
            .text,
        REPLY
    );
    let (events, _receiver) = mpsc::channel(4);
    assert_eq!(
        translate_segment_with_completeness_streaming(
            request(),
            &StreamEventSink::Immediate(events),
            StreamOutputMode::Validated,
            ChunkTiming::new(false),
        )
        .await
        .unwrap()
        .text,
        REPLY
    );
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests.iter() {
        let (_, body) = request.split_once("\r\n\r\n").unwrap();
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["messages"][0]["content"], expected(FIRST));
    }
}

#[test]
fn sole_wrapped_markdown_body_uses_owned_flanks() {
    const LINK: &str = "[Read the prior report before the next review.](/docs/prior-report)\n";
    const STRONG: &str = "**Restart the server only after the backup finishes.**\n";
    let config = make_protected_block_config("http://127.0.0.1:9/v1");
    let segmenter = fallback_segmenter();
    let opts = PromptOpts {
        document_translation_policy: Some(DocumentTranslationPolicy::TranslateAll),
        ..PromptOpts::default()
    };
    let plan = |source: &str| {
        plan_translation(
            source,
            "zh",
            &config,
            &segmenter,
            &TemplateType::Default,
            &opts,
        )
        .unwrap()
    };

    for source in [
        "Read [the prior report](/post/prior-report) before **the next review**.\n",
        "[Read `tool --help` before deploying.](/docs/tools)\n",
        "**Read https://example.test before continuing.**\n",
    ] {
        let planned = plan(source);
        assert_eq!(planned.segments, [source]);
        assert_eq!(planned.reconstruct(&planned.segments), source);
    }

    let html = format!("<script>\n\n{STRONG}\n</script>\n");
    let planned = plan(&html);
    assert_eq!(planned.segments, [STRONG]);
    assert_eq!(planned.reconstruct(&planned.segments), html);

    let fenced = format!("```markdown\n{STRONG}```\n");
    let planned = plan(&fenced);
    assert!(planned.segments.is_empty());
    assert_eq!(planned.reconstruct(&planned.segments), fenced);

    for (source, body, reply, expected) in [
        (
            LINK,
            "Read the prior report before the next review.",
            "在下一次评审之前阅读先前的报告。",
            "[在下一次评审之前阅读先前的报告。](/docs/prior-report)\n",
        ),
        (
            STRONG,
            "Restart the server only after the backup finishes.",
            "仅在备份完成后重启服务器。",
            "**仅在备份完成后重启服务器。**\n",
        ),
        (
            "[**Do not deploy the patch unless the review is complete.**](/docs/change-control \"Change control\")\n",
            "Do not deploy the patch unless the review is complete.",
            "除非审查已完成，否则不要部署该补丁。",
            "[**除非审查已完成，否则不要部署该补丁。**](/docs/change-control \"Change control\")\n",
        ),
    ] {
        let planned = plan(source);
        assert_eq!(planned.segments, [body], "{source:?}");
        assert_eq!(planned.reconstruct(&planned.segments), source);
        let output = planned.reconstruct(&[reply.to_owned()]);
        assert_eq!(output, expected);
        assert_eq!(markdown_structure(&output), markdown_structure(source));
    }

    assert_eq!(
        plan(LINK).reconstruct(&["译文](/other) ".to_owned()]),
        "[译文](/other) ](/docs/prior-report)\n"
    );
}

async fn translated_source(source: &str) -> (String, Vec<String>) {
    let segmenter = fallback_segmenter();
    let planning_config = leaf_fixture_config(&make_stream_config("http://127.0.0.1:9/v1"), source);
    let opts = PromptOpts {
        document_translation_policy: Some(DocumentTranslationPolicy::TranslateAll),
        ..PromptOpts::default()
    };
    let plan = plan_translation(
        source,
        "zh",
        &planning_config,
        &segmenter,
        &TemplateType::Default,
        &opts,
    )
    .unwrap();
    let server = start_capturing_mock_server(
        plan.segments
            .iter()
            .map(|segment| {
                MockResponse::Json(if segment == "[]" {
                    segment.clone()
                } else {
                    "译".repeat(segment.chars().count().div_ceil(2))
                })
            })
            .collect(),
    )
    .await;
    let config = leaf_fixture_config(&make_stream_config(&server.endpoint_url), source);
    let tmp = tempfile::tempdir().unwrap();
    let history = HistoryDB::new(tmp.path().join("history.db"));
    let client = TranslationClient::new(config.clone()).unwrap();
    let ctx = TranslationCtx {
        config: &config,
        client: &client,
        segmenter: &segmenter,
        history: &history,
        cache_enabled: false,
    };
    let outcome = translate_text(source, "zh", &TemplateType::Default, &opts, &ctx)
        .await
        .unwrap();
    assert!(
        outcome.completeness_degraded_segments.is_empty(),
        "fixture must not bypass completeness"
    );
    let requests = server
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| {
            let (_, body) = request.split_once("\r\n\r\n").expect("captured HTTP body");
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            let prompt = body["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap();
            prompt
                .split_once("\n\n")
                .expect("default prompt source boundary")
                .1
                .to_owned()
        })
        .collect();
    (outcome.text, requests)
}

async fn reference_label(form: &str) {
    let source =
        format!("{form}\n\n[the public reference guide]: ../guide#install \"Guide title\"\n");
    let (output, requests) = translated_source(&source).await;
    assert!(
        output.contains("[译"),
        "visible reference label was not translated: {output:?}"
    );
    assert!(
        requests
            .iter()
            .any(|request| request.contains("the public reference guide")),
        "label must reach the provider"
    );
    assert!(requests
        .iter()
        .all(|request| !request.contains("../guide#install") && !request.contains("Guide title")));
    assert_eq!(markdown_structure(&source), markdown_structure(&output));
    assert!(output.contains("[the public reference guide]: ../guide#install \"Guide title\""));
}

#[tokio::test]
async fn shortcut_link_label_reaches_provider() {
    reference_label("[the public reference guide]").await;
}
#[tokio::test]
async fn collapsed_link_label_reaches_provider() {
    reference_label("[the public reference guide][]").await;
}
#[tokio::test]
async fn shortcut_image_label_reaches_provider() {
    reference_label("![the public reference guide]").await;
}
#[tokio::test]
async fn collapsed_image_label_reaches_provider() {
    reference_label("![the public reference guide][]").await;
}

#[tokio::test]
async fn reference_binding_uses_parser_normalization_and_first_definition() {
    for source in [
        "[Mixed   ID] [mixed id][] ![MIXED ID] ![Mixed ID][]\n\n[Mixed ID]: ../first#片段 \"First title\"\n[mixed id]: /wrong \"Wrong title\"\n",
        "[Straße] ![STRASSE][]\n\n[strasse]: ../unicode#目标 \"Unicode title\"\n",
        "[the public reference guide \\]] ![the public reference guide \\[]\n\n[the public reference guide \\]]: ../close#目标 \"Close title\"\n[the public reference guide \\[]: ../open#目标 \"Open title\"\n",
        "![the \\*public\\* guide &amp; café][]\n\n[the \\*public\\* guide &amp; café]: ../atom#目标 \"Atom title\"\n",
        "[![the public reference guide]](../outer \"Outer title\")\n\n[the public reference guide]: ../image#目标 \"Image title\"\n",
        "[the public reference guide][MiXeD   ID] ![the public reference guide][mixed id]\n\n[Mixed ID]: ../first#片段 \"First title\"\n",
        "[the public reference guide](../guide#片段 \"Title\") ![the public reference guide](../image.png \"Image title\")\n",
    ] {
        let (output, requests) = translated_source(source).await;
        assert!(output.contains("[译"), "display text must translate: {output:?}");
        assert!(!requests.is_empty());
        assert!(Parser::new(&output).all(|event| !matches!(event, Event::Text(text) if text.chars().any(|character| character.is_ascii_alphabetic()))), "every display label must translate: {output:?}");
        let structure = markdown_structure(source);
        for (target, title) in structure.links.iter().chain(&structure.images) {
            assert!(requests.iter().all(|request| !request.contains(target) && (title.is_empty() || !request.contains(title))), "bound destination/title must remain source-owned");
        }
        assert_eq!(markdown_structure(source), markdown_structure(&output), "original resolved target/title binding: {output:?}");
    }
}

#[tokio::test]
async fn escaped_punctuation_is_source_owned_atomically() {
    let source = "[the \\*public\\* guide](../guide#install \"Guide title\")\n";
    let (output, requests) = translated_source(source).await;
    assert_eq!(
        output.matches("\\*").count(),
        2,
        "escaped punctuation must survive the actual translation: {output:?}"
    );
    assert!(requests
        .iter()
        .all(|request| !request.contains('*') && !request.contains("../guide#install")));
    assert!(output.contains("译"));
    assert_eq!(markdown_structure(source), markdown_structure(&output));
}

#[tokio::test]
async fn nested_inline_entity_html_and_code_controls() {
    let source = "# **the \\*public\\* guide &amp; café 世界**\r\n\r\n[<span title=\"keep\">the \\*public\\* guide &amp; café</span> `keep code`](../guide#install \"Guide title\")\r\n\r\n![the \\*public\\* guide &amp; café](../image.png \"Image title\")\r\n\r\n```rust\r\nkeep_fence();\r\n```\r\n";
    let (output, requests) = translated_source(source).await;
    assert_eq!(output.matches("\\*").count(), 6);
    assert_eq!(output.matches("&amp;").count(), 3);
    for protected in [
        "<span title=\"keep\">",
        "</span>",
        "`keep code`",
        "```rust\r\nkeep_fence();\r\n```",
    ] {
        assert!(output.contains(protected), "lost {protected:?}: {output:?}");
    }
    assert!(requests.iter().all(|request| !request.contains('*')
        && !request.contains("&amp;")
        && !request.contains("keep_fence")
        && !request.contains("<span")
        && !request.contains("keep code")));
    assert_eq!(markdown_structure(source), markdown_structure(&output));
}

#[test]
fn actual_owner_opaque_and_section_scan_visits_scale_with_input() {
    for n in [128, 256] {
        let source = "# Heading `code`\n\n".repeat(n);
        let config = make_stream_config("http://127.0.0.1:9/v1");
        let segmenter = fallback_segmenter();
        let (plan, visits) = counted(|| {
            plan_translation(
                &source,
                "zh",
                &config,
                &segmenter,
                &TemplateType::Default,
                &PromptOpts::default(),
            )
            .unwrap()
        });
        assert_eq!(plan.reconstruct(&plan.segments), source);
        for (kind, count) in visits[..3].iter().enumerate() {
            assert!(
                *count <= n * 16,
                "actual scan kind={kind} n={n} visits={visits:?}"
            );
        }
        eprintln!("actual ownership scans n={n} visits={visits:?}");
    }
}

#[test]
fn unmatched_fence_scan_visits_scale_without_changing_ranges() {
    for n in [128, 256] {
        let source = "```rust\nplain text\n".repeat(n);
        let (ranges, visits) = counted(|| protected_markdown_block_ranges(&source));
        assert!(
            ranges.is_empty(),
            "unmatched backtick openers remain unprotected by this helper"
        );
        assert!(
            visits[3] <= n * 16,
            "actual fence suffix visits n={n} visits={visits:?}"
        );
        eprintln!("actual fence scans n={n} visits={visits:?}");
    }
}

#[tokio::test]
async fn model_changes_to_malformed_links_publish_without_repair_in_all_modes() {
    let source = "[broken\nlabel]](/unclosed";
    let destination = "/unclosed";
    let source_structure = markdown_structure(source);
    assert!(
        source_structure.links.is_empty(),
        "malformed CommonMark must remain literal"
    );
    assert!(
        has_unparsed_link_syntax(source),
        "CommonMark literal must be recognized before Optimistic publication"
    );
    assert!(!has_unparsed_link_syntax("[valid](https://example.test)"));
    assert!(!has_unparsed_link_syntax("`literal ]( code`"));

    let opts = PromptOpts {
        document_translation_policy: Some(DocumentTranslationPolicy::TranslateAll),
        ..PromptOpts::default()
    };
    let segmenter = fallback_segmenter();
    let planning_config = make_stream_config("http://127.0.0.1:9/v1");
    let plan = plan_translation(
        source,
        "zh",
        &planning_config,
        &segmenter,
        &TemplateType::Default,
        &opts,
    )
    .unwrap();
    let planned_inputs = plan.segments.clone();
    let boundary_segment = planned_inputs
        .iter()
        .position(|segment| segment.contains("]("))
        .expect("malformed link delimiter must reach a planned model segment");
    let mock_replies: Vec<_> = planned_inputs
        .iter()
        .enumerate()
        .map(|(index, segment)| {
            let translation = "译".repeat((segment.len() / 3).max(1));
            if index == boundary_segment {
                format!("{translation} [修复后的链接]({destination})")
            } else {
                translation
            }
        })
        .collect();
    let expected_output = plan.reconstruct(&mock_replies);
    assert_eq!(
        markdown_structure(&expected_output).links,
        vec![(destination.to_owned(), String::new())],
        "adversarial mock must turn the literal into a parsed link"
    );

    for output_mode in [
        None,
        Some(StreamOutputMode::Validated),
        Some(StreamOutputMode::Optimistic),
    ] {
        // All output modes send SSE; completed model text remains unchanged.
        let responses = mock_replies
            .iter()
            .cloned()
            .map(|response| MockResponse::Sse(vec![response]))
            .collect();
        let server = start_capturing_mock_server(responses).await;
        let config = make_stream_config(&server.endpoint_url);
        let runtime_plan = plan_translation(
            source,
            "zh",
            &config,
            &segmenter,
            &TemplateType::Default,
            &opts,
        )
        .unwrap();
        assert_eq!(runtime_plan.segments, planned_inputs);

        let tmp = tempfile::tempdir().unwrap();
        let history = HistoryDB::new(tmp.path().join("history.db"));
        let client = TranslationClient::new(config.clone()).unwrap();
        let ctx = TranslationCtx {
            config: &config,
            client: &client,
            segmenter: &segmenter,
            history: &history,
            cache_enabled: false,
        };

        if let Some(output_mode) = output_mode {
            let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(64);
            let outcome = translate_text_stream_with_mode(
                source,
                "zh",
                &TemplateType::Default,
                &opts,
                &ctx,
                output_mode,
                event_tx,
            )
            .await
            .unwrap();
            assert_eq!(outcome.text, expected_output);
            let mut tokens = String::new();
            while let Some(event) = event_rx.recv().await {
                if let StreamEvent::Token(text) = event {
                    tokens.push_str(&text);
                }
            }
            assert_eq!(tokens, expected_output);
        } else {
            let input_path = tmp.path().join("malformed.md");
            let output_path = tmp.path().join("existing.md");
            std::fs::write(&input_path, source).unwrap();
            std::fs::write(&output_path, "existing translation\n").unwrap();
            let outcome = translate_file(
                &input_path,
                Some(&output_path),
                "zh",
                &TemplateType::Default,
                &opts,
                &ctx,
            )
            .await
            .unwrap();
            assert_eq!(outcome.text, expected_output);
            assert_eq!(
                std::fs::read_to_string(output_path).unwrap(),
                expected_output
            );
        }

        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(
            requests.len(),
            planned_inputs.len(),
            "completed model content must not retry"
        );
        let captured_inputs: Vec<_> = requests
            .iter()
            .map(|request| {
                let (_, body) = request.split_once("\r\n\r\n").expect("captured HTTP body");
                let payload: serde_json::Value = serde_json::from_str(body).unwrap();
                assert_eq!(payload["stream"], true);
                let prompt = payload["messages"]
                    .as_array()
                    .and_then(|messages| messages.last())
                    .and_then(|message| message["content"].as_str())
                    .unwrap();
                prompt
                    .split_once("\n\n")
                    .expect("default prompt source boundary")
                    .1
                    .to_owned()
            })
            .collect();
        assert_eq!(captured_inputs.len(), planned_inputs.len());
        for planned in &planned_inputs {
            assert!(
                captured_inputs
                    .iter()
                    .any(|captured| captured.contains(planned.trim())),
                "planned input was not captured: {planned:?}"
            );
        }
        assert!(
            captured_inputs
                .iter()
                .any(|input| input.contains("]](/unclosed")),
            "malformed multiline syntax must reach the mock provider"
        );
    }
}

#[test]
fn malformed_inline_link_softbreak_is_guarded_before_optimistic_publication() {
    let source =
        "Translate the malformed link [broken]\n(unclosed destination with enough surrounding words to explain the literal.";
    assert!(markdown_structure(source).links.is_empty());
    assert!(
        has_unparsed_link_syntax(source),
        "a parser soft break must not hide an unparsed inline-link candidate"
    );
}

#[test]
fn unresolved_reference_link_is_guarded_before_optimistic_publication() {
    let source =
        "Translate this unresolved reference [broken][missing] with enough surrounding words to explain the literal.";
    assert!(markdown_structure(source).links.is_empty());
    assert!(
        has_unparsed_link_syntax(source),
        "an unresolved parser reference must be recognized before Optimistic publication"
    );
}

#[test]
fn markdown_link_classification_preserves_valid_ownership_and_guards_unresolved_forms() {
    for source in [
        "[inline](https://example.test)",
        "[multi\nline](https://example.test)",
        "[label][ref]\n\n[ref]: /target",
        "[label][]\n\n[label]: /target",
        "[label]\n\n[label]: /target",
        "![image](https://example.test/image.png)",
        "![image][ref]\n\n[ref]: /image.png",
        "![image][]\n\n[image]: /image.png",
        "![image]\n\n[image]: /image.png",
    ] {
        let structure = markdown_structure(source);
        assert!(
            structure.links.len() + structure.images.len() > 0,
            "valid parser control was not a link: {source:?}"
        );
        assert!(
            !has_unparsed_link_syntax(source),
            "valid parser-owned syntax must stay Optimistic: {source:?}"
        );
    }
    for source in [
        "[broken][missing]",
        "[broken][]",
        "[broken]",
        "![broken][missing]",
        "![broken][]",
        "![broken]",
    ] {
        let structure = markdown_structure(source);
        assert!(
            structure.links.is_empty() && structure.images.is_empty(),
            "unresolved syntax must remain literal at the CommonMark layer: {source:?}"
        );
        assert!(
            has_unparsed_link_syntax(source),
            "unresolved parser reference must select Validated mode: {source:?}"
        );
    }
    assert!(has_unparsed_link_syntax("[broken]\n(unclosed destination)"));
    assert!(has_unparsed_link_syntax(
        r"\[escaped\]\(https://example.test\)"
    ));
    assert!(!has_unparsed_link_syntax("`literal ]( code`"));
    assert!(!has_unparsed_link_syntax("```\n[broken][missing]\n```"));
    assert!(!has_unparsed_link_syntax(
        "ordinary Optimistic text without Markdown links"
    ));
}

#[tokio::test]
async fn literal_emphasis_keeps_delimiters_and_flanking_punctuation() {
    for source in [
        "**Label:**Body continues here.",
        "**Label：**Body continues here.",
        "__Label:__Body continues here.",
        "**Label:**Body continues.**Other:**More words follow.",
        "**Label:** Body continues here.",
        "**Label**: Body continues here.",
        "A * B and C _ D.",
        "tail*",
        "_",
        "some_name_here",
        "**Label🫠**Body continues here.",
    ] {
        let (output, requests) = translated_source(source).await;
        assert!(
            requests.iter().all(|request| !request.contains(['*', '_'])),
            "literal delimiters must not reach the model: {requests:?}"
        );
        assert_eq!(source.matches('*').count(), output.matches('*').count());
        assert_eq!(source.matches('_').count(), output.matches('_').count());
        assert_eq!(markdown_structure(source), markdown_structure(&output));
        for flank in [":**", "：**", ":__", "🫠**"] {
            if source.contains(flank) && markdown_structure(source).inline.is_empty() {
                assert!(
                    output.contains(flank),
                    "source punctuation must stay adjacent"
                );
            }
        }
        if source.contains("Body") {
            assert!(output.contains("译"), "text must still translate");
            assert!(!output.contains("Label") && !output.contains("Body"));
        }
    }
}

#[test]
fn literal_delimiter_ownership_keeps_bare_urls_intact() {
    let config = make_stream_config("http://127.0.0.1:9/v1");
    let segmenter = fallback_segmenter();
    for url in [
        "https://example.test/some_path",
        "https://example.test/search?q=prefix*",
    ] {
        let source = format!("Read {url} for further details.");
        let plan = plan_translation(
            &source,
            "zh",
            &config,
            &segmenter,
            &TemplateType::Default,
            &PromptOpts::default(),
        )
        .unwrap();
        // A provider can preserve a URL only if its complete bytes reach one request.
        let translations: Vec<_> = plan
            .segments
            .iter()
            .map(|segment| {
                if segment.contains(url) {
                    format!("译文 {url} 译文")
                } else {
                    "译文".to_owned()
                }
            })
            .collect();
        assert!(
            plan.reconstruct(&translations).contains(url),
            "URL was split: {url}"
        );
    }
}

#[tokio::test]
async fn table_cells_translate_without_repairing_source_layout() {
    for source in [
        "Header one |\nHeader two |\n|---|---|\nRow one |\n| Value one | Value two |\n",
        "Header one |\nHeader two |\n| Value one | Value two |\n",
        "Header one | Header two\n--- | ---\nValue one | Value two\nRagged one\nRagged two\n",
        "| Header one | Header two |\r\n| :--- | ---: |\r\n| Value one | Value two |\r\n",
        "| [Visible label](https://example.com/a|b) | `keep | code` |\n| --- | --- |\n| Value one | Value two |\n",
    ] {
        let (output, requests) = translated_source(source).await;
        assert_eq!(markdown_structure(source), markdown_structure(&output));
        let layout = |text: &str| text.chars().filter(|c| matches!(c, '|' | '\n' | '\r')).collect::<String>();
        assert_eq!(layout(source), layout(&output), "source table boundaries must survive");
        assert!(!requests.is_empty());
        assert!(requests.iter().all(|request| !request.contains('|') && !request.contains('\n')),
            "only cell text may reach the provider: {requests:?}");
        assert!(output.contains('译'));
        assert!(!output.contains("Header") && !output.contains("Value") && !output.contains("Ragged") && !output.contains("Visible"));
    }
}

#[tokio::test]
async fn all_urls_remain_source_owned_while_adjacent_prose_translates() {
    for source in [
        "https://example.com/plain-path\n",
        "[https://example.com/plain-path](https://example.com/plain-path)\n",
        "Before https://example.com/plain-path, after.\n",
        "Before https://example.com/some_path?q=prefix* after.\n",
        "[Visible label](https://example.com/plain-path) after.\n",
    ] {
        let (output, requests) = translated_source(source).await;
        assert_eq!(
            hymt_core::completeness::preserved_urls(source),
            hymt_core::completeness::preserved_urls(&output)
        );
        assert!(requests.iter().all(|request| !request.contains("https://")));
        assert_eq!(markdown_structure(source), markdown_structure(&output));
        if source.contains("Before") || source.contains("Visible") {
            assert!(!requests.is_empty());
            assert!(output.contains('译'));
        } else {
            assert!(requests.is_empty());
            assert_eq!(output, source);
        }
    }
}

#[tokio::test]
async fn adjacent_url_owners_leave_prose_translatable() {
    let config = make_stream_config("http://127.0.0.1:9/v1");
    let segmenter = fallback_segmenter();
    let opts = PromptOpts {
        document_translation_policy: Some(DocumentTranslationPolicy::TranslateAll),
        ..PromptOpts::default()
    };
    for source in [
        "|https://example.test/x|Visible|\n|---|---|\n",
        "| https://example.test/x | Visible |\n| --- | --- |\n",
        "https://example.test/x**Visible**",
        "https://example.test/x **Visible**",
        "https://example.test/x*Visible*",
        "https://example.test/x`kept`Visible",
        "https://example.test/x<span>Visible</span>",
        "https://example.test/x|Visible",
        "https://example.test/x**Visible**.",
        "https://example.test/x*Visible*，",
        "https://example.test/x**Visible**，Body",
        "https://example.test/x**Visible**, Body",
        "Body ，_Visible_",
        "Body，_Visible_",
        "_Visible_，Body",
        "|https://example.test/x**Visible**|Other|\n|---|---|\n",
        "https://example.test/x**Visible**[Other](https://other.test)",
        "https://example.test/x**Visible**)Other",
        "https://example.test/a_b_(c) **Visible**",
        "https://example.test/x[Visible](https://example.test/a*b*c|d)",
        "https://example.test/x![Visible](https://example.test/a*b*c|d)",
    ] {
        let plan = plan_translation(
            source,
            "zh",
            &config,
            &segmenter,
            &TemplateType::Default,
            &opts,
        )
        .unwrap();
        assert!(
            plan.segments
                .iter()
                .any(|segment| segment.contains("Visible")),
            "adjacent prose must enter the real planner: {source:?}: {:?}",
            plan.segments
        );
        assert_eq!(plan.reconstruct(&plan.segments), source);
        let (output, requests) = translated_source(source).await;
        assert!(requests.iter().any(|request| request.contains("Visible")));
        assert!(requests.iter().all(|request| !request.contains("https://")));
        assert!(!output.contains("Visible"), "{source:?}: {output:?}");
        assert!(output.contains('译'));
        assert_eq!(
            hymt_core::completeness::preserved_urls(source),
            hymt_core::completeness::preserved_urls(&output)
        );
        if source.contains("`kept`") {
            assert!(output.contains("`kept`"));
        }
    }
}

#[tokio::test]
async fn paragraph_boundaries_are_source_owned() {
    let source = "First paragraph contains the first factual claim.\n\nSecond paragraph contains a different factual claim.\n\nThird paragraph contains the final factual claim.\n";
    let (output, requests) = translated_source(source).await;
    assert_eq!(
        requests.len(),
        3,
        "each paragraph needs an independently validated translation"
    );
    assert!(requests.iter().all(|request| !request.contains("\n\n")));
    assert_eq!(output.matches("\n\n").count(), 2);
    for label in ["First", "Second", "Third"] {
        assert!(requests.iter().any(|request| request.contains(label)));
        assert!(!output.contains(label));
    }
}

#[test]
fn adjacent_url_markup_keeps_complete_link_labels_translatable() {
    let config = make_stream_config("http://127.0.0.1:1");
    let segmenter = fallback_segmenter();
    for (source, label) in [
        ("__https://example.test/repo-one__[visible words before the next link](https://example.test/repo-two)", "visible words before the next link"),
        ("__https://example.test/repo-two__[Figure A](#fig:sample)and all of", "Figure A"),
        ("https://example.com/path[visible label](https://example.net/next)", "visible label"),
    ] {
        let plan = plan_translation(source, "fr", &config, &segmenter, &TemplateType::Default, &PromptOpts::default()).unwrap();
        assert!(plan.segments.iter().any(|segment| segment.contains(label)), "link label swallowed: {:?}", plan.segments);
        let output = plan.reconstruct(&vec!["Traduction".to_owned(); plan.segment_count()]);
        assert!(!output.contains(label));
    }
}
