//! Deterministic local classification.
//!
//! Prompt text only ever influences how capable a model is preferred. It is
//! never consulted for permissions, budgets, or provider eligibility.

use serde::{Deserialize, Serialize};
use sluice_core::{ChatRequest, ResponseFormat, Role, tokens};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Greeting,
    SimpleConversation,
    FactualLookup,
    Translation,
    Summarization,
    Extraction,
    DataTransformation,
    BasicMath,
    SimpleCodeGeneration,
    CodeCompletion,
    SingleFileEdit,
    MultiFileEdit,
    CodeReview,
    Debugging,
    RepositoryAnalysis,
    ArchitectureDesign,
    DatabaseAnalysis,
    InfrastructureTroubleshooting,
    IncidentTriage,
    MultiStepReasoning,
    LongContextAnalysis,
    ToolExecution,
    AgenticWorkflow,
    SecuritySensitive,
    HighStakes,
    Multimodal,
}

impl Category {
    pub fn is_coding(self) -> bool {
        use Category::*;
        matches!(
            self,
            SimpleCodeGeneration
                | CodeCompletion
                | SingleFileEdit
                | MultiFileEdit
                | CodeReview
                | Debugging
                | RepositoryAnalysis
                | ToolExecution
                | AgenticWorkflow
        )
    }
    pub fn is_reasoning(self) -> bool {
        use Category::*;
        matches!(
            self,
            ArchitectureDesign
                | DatabaseAnalysis
                | InfrastructureTroubleshooting
                | IncidentTriage
                | MultiStepReasoning
                | SecuritySensitive
                | HighStakes
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    Low,
    Medium,
    High,
    Critical,
}

/// Observable facts about a request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Features {
    pub input_tokens: u64,
    pub estimated_output_tokens: u64,
    pub conversation_depth: usize,
    pub files: usize,
    pub code_blocks: usize,
    pub language: Option<String>,
    pub tools: usize,
    pub tool_results: usize,
    pub failed_tool_results: usize,
    pub structured: bool,
    pub multimodal: bool,
    pub question: bool,
    pub user_chars: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Classification {
    pub category: Category,
    pub level: u8,
    pub risk: Risk,
    pub confidence: f64,
    pub features: Features,
    /// Adjustments applied, in order, for explainability.
    pub reasons: Vec<String>,
}

const SCAN: usize = 16 << 10;
const EXTENSIONS: &[(&str, &str)] = &[
    (".rs", "rust"),
    (".py", "python"),
    (".tsx", "typescript"),
    (".ts", "typescript"),
    (".js", "javascript"),
    (".go", "go"),
    (".java", "java"),
    (".kt", "kotlin"),
    (".cpp", "cpp"),
    (".rb", "ruby"),
    (".php", "php"),
    (".cs", "csharp"),
    (".sql", "sql"),
    (".yaml", "yaml"),
    (".yml", "yaml"),
    (".toml", "toml"),
    (".json", "json"),
    (".sh", "shell"),
    (".tf", "terraform"),
    (".c", "c"),
    (".h", "c"),
];

type Rule = (Category, u8, &'static [&'static str]);
/// First match wins, so specific intents precede generic ones.
const RULES: &[Rule] = &[
    (Category::IncidentTriage, 5, &["incident", "outage", "postmortem", "root cause", "sev1", "sev-1", "production is down", "on-call"]),
    (
        Category::ArchitectureDesign,
        5,
        &["architecture", "system design", "design a system", "trade-off", "tradeoffs", "scalab", "arsitektur"],
    ),
    (Category::RepositoryAnalysis, 5, &["codebase", "repository", "entire repo", "this repo", "across the project"]),
    (Category::MultiFileEdit, 5, &["refactor", "across files", "multiple files", "migrate the", "all files"]),
    (
        Category::Debugging,
        4,
        &[
            "debug",
            "stack trace",
            "traceback",
            "segfault",
            "panicked at",
            "exception",
            "why does this fail",
            "not working",
            "fix the bug",
            "fix this bug",
            "perbaiki",
        ],
    ),
    (Category::CodeReview, 4, &["code review", "review this", "review the", "pull request"]),
    (
        Category::InfrastructureTroubleshooting,
        4,
        &["kubernetes", "kubectl", "terraform", "nginx", "docker", "crashloop", "ingress", "helm", "systemd"],
    ),
    (
        Category::DatabaseAnalysis,
        4,
        &["query plan", "explain analyze", "deadlock", "slow query", "schema design", "index on", "postgres", "mysql"],
    ),
    (Category::Translation, 1, &["translate", "translation", "terjemahkan"]),
    (Category::Summarization, 2, &["summarize", "summarise", "summary of", "tl;dr", "ringkas"]),
    (Category::Extraction, 2, &["extract", "list all the", "pull out"]),
    (Category::DataTransformation, 2, &["convert", "to json", "to csv", "reformat", "transform this"]),
    (Category::MultiStepReasoning, 4, &["prove", "step by step", "derive", "optimize", "analyze", "analyse", "compare", "evaluate"]),
    (Category::SingleFileEdit, 3, &["edit", "modify", "change the", "update the", "add a method", "rename"]),
    (
        Category::SimpleCodeGeneration,
        3,
        &["write a function", "write a script", "implement", "write code", "unit test", "regex", "function that", "buatkan"],
    ),
    (Category::FactualLookup, 1, &["what is", "who is", "when did", "where is", "define", "capital of", "apa itu", "siapa"]),
];
const SECURITY: &[&str] = &[
    "vulnerability",
    "exploit",
    "cve-",
    "penetration test",
    "private key",
    "credential",
    "password hash",
    "authentication bypass",
    "encryption key",
];
const STAKES: &[&str] = &[
    "diagnosis",
    "dosage",
    "lawsuit",
    "legal advice",
    "wire transfer",
    "tax return",
    "medication",
    "delete production",
    "drop table",
    "production database",
];
const GREETINGS: &[&str] = &[
    "hi",
    "hello",
    "hey",
    "thanks",
    "thank you",
    "ok",
    "okay",
    "good morning",
    "good evening",
    "halo",
    "hai",
    "terima kasih",
    "selamat pagi",
    "ping",
];

fn head(s: &str) -> &str {
    let mut n = s.len().min(SCAN);
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

/// Substring search that requires a word start, so "prove" skips "improve".
fn has(text: &str, needle: &str) -> bool {
    text.match_indices(needle).any(|(i, _)| i == 0 || !text.as_bytes()[i - 1].is_ascii_alphanumeric())
}

fn features(req: &ChatRequest, goal: &str, input_tokens: u64) -> Features {
    let mut f = Features { input_tokens, tools: req.tools.len(), multimodal: req.has_images() || req.has_audio(), ..Default::default() };
    f.structured = req.response_format != ResponseFormat::Text;
    f.user_chars = goal.len();
    f.question = goal.contains('?');
    for m in &req.messages {
        match m.role {
            Role::User => f.conversation_depth += 1,
            Role::Tool => {
                f.tool_results += 1;
                let failed = m.is_error
                    || m.texts().next().is_some_and(|t| {
                        let t = t.trim_start();
                        t.starts_with("Error") || t.starts_with("error:") || t.starts_with("Traceback")
                    });
                f.failed_tool_results += failed as usize;
            }
            _ => {}
        }
    }
    f.code_blocks = goal.matches("```").count() / 2;
    let mut files = std::collections::BTreeSet::new();
    for w in goal.split(|c: char| c.is_whitespace() || "`'\"(),;<>[]".contains(c)) {
        let w = w.trim_end_matches(['.', ':', '?', '!']);
        if w.len() > 160 || w.contains("://") {
            continue;
        }
        if let Some((ext, lang)) = EXTENSIONS.iter().find(|(e, _)| w.len() > e.len() && w.ends_with(e)) {
            let _ = ext;
            files.insert(w);
            f.language.get_or_insert_with(|| lang.to_string());
        }
    }
    f.files = files.len();
    f.estimated_output_tokens = (tokens::estimate(goal) / 2).clamp(64, 4096) + 400 * (f.code_blocks + f.files).min(8) as u64;
    if let Some(m) = req.max_output_tokens {
        f.estimated_output_tokens = f.estimated_output_tokens.min(m);
    }
    f
}

pub fn classify(req: &ChatRequest, input_tokens: u64) -> Classification {
    let goal = req.messages.iter().rev().find(|m| m.role == Role::User).map(|m| m.joined_text()).unwrap_or_default();
    let goal = head(&goal).to_lowercase();
    let f = features(req, &goal, input_tokens);
    let mut reasons = vec![];
    let trimmed = goal.trim().trim_end_matches(['!', '.', '?', ',']);

    let (mut category, mut level, mut confidence) = if GREETINGS.contains(&trimmed) {
        (Category::Greeting, 1, 0.98)
    } else if let Some((c, l, _)) = RULES.iter().find(|(_, _, k)| k.iter().any(|k| has(&goal, k))) {
        // Several matching intents make the first match less certain.
        let hits = RULES.iter().filter(|(_, _, k)| k.iter().any(|k| has(&goal, k))).count();
        (*c, *l, if hits == 1 { 0.85 } else { 0.7 })
    } else if is_arithmetic(trimmed) {
        (Category::BasicMath, 1, 0.95)
    } else if f.files > 1 {
        (Category::MultiFileEdit, 5, 0.7)
    } else if f.files == 1 {
        (Category::SingleFileEdit, 3, 0.7)
    } else if f.code_blocks > 0 {
        (Category::CodeCompletion, 3, 0.6)
    } else if f.user_chars < 280 {
        (Category::SimpleConversation, 2, 0.6)
    } else {
        (Category::MultiStepReasoning, 3, 0.45)
    };
    reasons.push(format!("intent {category:?} starts at level {level}"));

    let mut raise = |to: u8, why: &str, level: &mut u8| {
        if *level < to {
            *level = to;
            reasons.push(format!("{why}: at least level {to}"));
        }
    };
    if f.multimodal {
        category = Category::Multimodal;
        raise(3, "multimodal input", &mut level);
    }
    if f.input_tokens > 100_000 {
        if !category.is_coding() {
            category = Category::LongContextAnalysis;
        }
        raise(5, "very long context", &mut level);
    } else if f.input_tokens > 32_000 {
        raise(4, "long context", &mut level);
    } else if f.input_tokens > 8_000 {
        raise(3, "sizeable context", &mut level);
    }
    if f.tools > 0 && f.tool_results > 0 {
        if !category.is_coding() && !category.is_reasoning() {
            category = Category::AgenticWorkflow;
        }
        raise(3, "tool loop in progress", &mut level);
    } else if f.tools > 0 && level >= 2 {
        if category == Category::SimpleConversation {
            category = Category::ToolExecution;
        }
        raise(3, "tools offered", &mut level);
    }
    if f.structured {
        raise(2, "structured output", &mut level);
    }
    if f.files > 1 && category.is_coding() {
        raise(5, "multiple files", &mut level);
    }
    if f.failed_tool_results >= 2 {
        raise((level + 1).min(5), "repeated tool failures", &mut level);
    }
    let mut risk = if level >= 5 || matches!(category, Category::InfrastructureTroubleshooting | Category::IncidentTriage) {
        Risk::Medium
    } else {
        Risk::Low
    };
    if SECURITY.iter().any(|k| has(&goal, k)) {
        category = Category::SecuritySensitive;
        risk = Risk::High;
        raise(5, "security-sensitive", &mut level);
    }
    if STAKES.iter().any(|k| has(&goal, k)) {
        category = Category::HighStakes;
        risk = Risk::Critical;
        raise(6, "high-stakes", &mut level);
    }
    if f.conversation_depth > 1 && f.user_chars < 40 {
        // "do it" depends on context this heuristic does not weigh.
        confidence = f64::min(confidence, 0.5);
    }
    Classification { category, level, risk, confidence, features: f, reasons }
}

fn is_arithmetic(s: &str) -> bool {
    s.len() < 80
        && s.bytes().any(|b| b.is_ascii_digit())
        && s.bytes().any(|b| b"+-*/^".contains(&b))
        && s.bytes().all(|b| b.is_ascii_digit() || b" +-*/^().=".contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sluice_core::{Message, ToolDef};

    fn c(text: &str) -> Classification {
        let r = ChatRequest { messages: vec![Message::text(Role::User, text)], ..Default::default() };
        classify(&r, tokens::estimate_request(&r))
    }

    #[test]
    fn categories() {
        use Category::*;
        for (t, want, level) in [
            ("Hello!", Greeting, 1),
            ("12 * (3 + 4) = ?", BasicMath, 1),
            ("What is the capital of France?", FactualLookup, 1),
            ("Translate 'good night' to Indonesian", Translation, 1),
            ("Summarize this paragraph", Summarization, 2),
            ("Write a function that reverses a list", SimpleCodeGeneration, 3),
            ("Debug this traceback please", Debugging, 4),
            ("My pod is in crashloop on kubernetes", InfrastructureTroubleshooting, 4),
            ("Refactor src/a.rs and src/b.rs", MultiFileEdit, 5),
            ("Propose an architecture for a payment system", ArchitectureDesign, 5),
            ("Is there an exploit for this vulnerability?", SecuritySensitive, 5),
            ("What dosage of ibuprofen is safe?", HighStakes, 6),
        ] {
            let r = c(t);
            assert_eq!((r.category, r.level), (want, level), "{t}: {r:?}");
        }
    }

    #[test]
    fn word_boundaries() {
        assert_ne!(c("How can I improve my sleep").category, Category::MultiStepReasoning);
    }

    #[test]
    fn long_context_and_failures_raise_level() {
        assert!(c(&"lorem ipsum dolor ".repeat(20_000)).level >= 4);
        let mut r = ChatRequest { messages: vec![Message::text(Role::User, "add a method to a.rs")], ..Default::default() };
        r.tools.push(ToolDef { name: "x".into(), description: None, parameters: serde_json::json!({}), strict: None });
        let before = classify(&r, 100).level;
        for i in 0..2 {
            r.messages.push(Message::tool_result(format!("{i}"), "Error: no such file", true));
        }
        assert_eq!(classify(&r, 100).level, before + 1);
    }

    #[test]
    fn huge_multibyte_prompts_do_not_panic() {
        c(&"é".repeat(20_000));
    }
}
