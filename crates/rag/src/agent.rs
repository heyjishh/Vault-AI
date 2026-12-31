//! Agentic workflows — Harvey-style multi-step legal agents.
//!
//! A workflow is a named sequence of steps. Each step runs grounded
//! retrieval (corpus, optionally web) guided by a step-specific focus,
//! producing cited findings. Step findings feed forward as context into
//! later steps, and a final report is synthesized from all of them.
//! Every claim keeps its citations; the report never invents sources.
//!
//! Built-ins: contract risk review, due diligence, legal memo drafting,
//! and the counter-argument brief (Piece 78).
//! Workflows are data (`Workflow` structs), so new ones can be added
//! without touching the engine.

use std::collections::HashSet;
use std::sync::Arc;

use legal_rag_common::{Error, Result};
use serde::Serialize;

use crate::query::{Citation, QueryMode, QueryService};

#[derive(Debug, Clone, Serialize)]
pub struct WorkflowStepDef {
    pub id: &'static str,
    pub name: &'static str,
    pub query_template: &'static str,
    pub focus: &'static str,
    pub mode: QueryMode,
    pub top_k: usize,
    pub use_web: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkflowDef {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub input_label: &'static str,
    pub report_instruction: &'static str,
    pub steps: &'static [WorkflowStepDef],
}

#[derive(Debug, Clone, Serialize)]
pub struct StepResult {
    pub step_id: String,
    pub name: String,
    pub findings: String,
    pub citations: Vec<Citation>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkflowRun {
    pub workflow_id: String,
    pub workflow_name: String,
    pub input: String,
    pub steps: Vec<StepResult>,
    pub final_report: String,
    pub citations: Vec<Citation>,
    /// finished | budget_tokens (Piece 80: per-run budget enforcement).
    pub stopped: String,
    /// Estimated tokens spent (the codebase's ≈4 chars/token estimate;
    /// provider-reported usage is billed separately by the server).
    pub tokens_estimate: u64,
}

// ---------------------------------------------------------------------------
// Built-in workflows
// ---------------------------------------------------------------------------

const REVIEW_STEPS: &[WorkflowStepDef] = &[
    WorkflowStepDef {
        id: "obligations",
        name: "Key obligations",
        query_template: "What are the key obligations of each party in {input}?",
        focus: "List each obligation with the obligated party and any deadlines.",
        mode: QueryMode::Mix,
        top_k: 5,
        use_web: false,
    },
    WorkflowStepDef {
        id: "termination",
        name: "Termination",
        query_template: "What are the termination provisions in {input}?",
        focus: "Notice periods, termination for convenience vs cause, and post-termination duties.",
        mode: QueryMode::Mix,
        top_k: 5,
        use_web: false,
    },
    WorkflowStepDef {
        id: "liability",
        name: "Liability & indemnity",
        query_template: "What liability caps, indemnification and limitation clauses exist in {input}?",
        focus: "Caps, carve-outs, indemnity triggers, and anything uncapped.",
        mode: QueryMode::Mix,
        top_k: 5,
        use_web: false,
    },
    WorkflowStepDef {
        id: "payment",
        name: "Payment terms",
        query_template: "What are the payment terms in {input}?",
        focus: "Amounts, schedule, late-payment consequences, and audit rights.",
        mode: QueryMode::Mix,
        top_k: 5,
        use_web: false,
    },
    WorkflowStepDef {
        id: "governing_law",
        name: "Governing law & disputes",
        query_template: "What governing law and dispute resolution provisions apply in {input}?",
        focus: "Jurisdiction, arbitration vs litigation, and venue.",
        mode: QueryMode::Mix,
        top_k: 5,
        use_web: false,
    },
];

const DD_STEPS: &[WorkflowStepDef] = &[
    WorkflowStepDef {
        id: "facts",
        name: "Key facts",
        query_template: "What are the key facts about {input} established in the corpus?",
        focus: "Dates, parties, amounts, and operative provisions. Distinguish established facts from assertions.",
        mode: QueryMode::Mix,
        top_k: 6,
        use_web: false,
    },
    WorkflowStepDef {
        id: "risks",
        name: "Risks & red flags",
        query_template: "What risks, red flags, or adverse provisions relate to {input}?",
        focus: "Anything a cautious reviewer would escalate: uncapped liability, change-of-control, non-competes, litigation exposure.",
        mode: QueryMode::Mix,
        top_k: 6,
        use_web: false,
    },
    WorkflowStepDef {
        id: "external",
        name: "External check",
        query_template: "Recent news, litigation, or regulatory action concerning {input}",
        focus: "Only report items with identifiable sources; mark speculation as such.",
        mode: QueryMode::Naive,
        top_k: 3,
        use_web: true,
    },
    WorkflowStepDef {
        id: "gaps",
        name: "Missing information",
        query_template: "Given the review so far, what is missing or ambiguous about {input}?",
        focus: "Concrete follow-up questions for counsel, not generic hedging.",
        mode: QueryMode::Mix,
        top_k: 4,
        use_web: false,
    },
];

const MEMO_STEPS: &[WorkflowStepDef] = &[
    WorkflowStepDef {
        id: "issues",
        name: "Issues",
        query_template: "What legal issues does this question raise: {input}?",
        focus: "Frame each issue as a crisp question a memo would answer.",
        mode: QueryMode::Mix,
        top_k: 5,
        use_web: false,
    },
    WorkflowStepDef {
        id: "rules",
        name: "Applicable rules",
        query_template: "What statutes, sections, or rules govern {input}?",
        focus: "Cite the exact provisions with their operative language.",
        mode: QueryMode::Mix,
        top_k: 6,
        use_web: false,
    },
    WorkflowStepDef {
        id: "analysis",
        name: "Analysis",
        query_template: "How do the applicable rules apply to the facts of {input}? Context from earlier steps: {context}",
        focus: "Apply rule to facts step by step; note counterarguments.",
        mode: QueryMode::Mix,
        top_k: 6,
        use_web: false,
    },
    WorkflowStepDef {
        id: "conclusion",
        name: "Conclusion",
        query_template: "What is the bottom-line answer to {input}? Context from earlier steps: {context}",
        focus: "A direct answer first, then the two or three reasons that carry it.",
        mode: QueryMode::Mix,
        top_k: 4,
        use_web: false,
    },
];

const COUNTER_STEPS: &[WorkflowStepDef] = &[
    WorkflowStepDef {
        id: "their_case",
        name: "Their strongest case",
        query_template: "Argue the strongest possible case AGAINST this position, as opposing counsel would: {input}",
        focus: "Make their best arguments at full strength — statutory text, precedent and policy. No strawmen.",
        mode: QueryMode::Mix,
        top_k: 6,
        use_web: false,
    },
    WorkflowStepDef {
        id: "exposure",
        name: "Where our position is exposed",
        query_template: "What weaknesses, gaps, or adverse material affect this position: {input}? Context from earlier steps: {context}",
        focus: "Facts we cannot prove, limitation and jurisdiction problems, adverse provisions, and concessions the other side will extract.",
        mode: QueryMode::Mix,
        top_k: 6,
        use_web: false,
    },
    WorkflowStepDef {
        id: "authorities_against",
        name: "Authorities they will cite",
        query_template: "What statutes, sections, and case law would opposing counsel cite against {input}?",
        focus: "Exact provisions and the holdings they would rely on; note how they would distinguish the authorities on our side.",
        mode: QueryMode::Mix,
        top_k: 6,
        use_web: false,
    },
    WorkflowStepDef {
        id: "rebuttal",
        name: "Our rebuttal",
        query_template: "How should each counter-argument be answered for {input}? Context from earlier steps: {context}",
        focus: "Point-by-point rebuttal, cheap concessions worth making, and the evidence or drafting changes that shore up each weak point.",
        mode: QueryMode::Mix,
        top_k: 5,
        use_web: false,
    },
];

pub const BUILTIN_WORKFLOWS: &[WorkflowDef] = &[
    WorkflowDef {
        id: "contract_review",
        name: "Contract risk review",
        description: "Extracts obligations, termination, liability, payment and governing-law provisions, then synthesizes a risk report.",
        input_label: "Contract or document to review",
        report_instruction: "You are a senior contracts lawyer. Write a risk review report with sections: Executive summary, Key obligations, Termination, Liability & indemnity, Payment terms, Governing law & disputes, Red flags. Every factual claim must carry its citation id like [doc:0]. Be direct about what is risky.",
        steps: REVIEW_STEPS,
    },
    WorkflowDef {
        id: "due_diligence",
        name: "Due diligence",
        description: "Establishes key facts, hunts for risks and red flags, checks external sources, and lists what is still missing.",
        input_label: "Subject of diligence",
        report_instruction: "You are a due-diligence lead. Write a diligence memo with sections: Executive summary, Established facts, Risks & red flags, External findings, Open questions for counsel. Distinguish established facts from inconclusive items. Every claim needs its citation id.",
        steps: DD_STEPS,
    },
    WorkflowDef {
        id: "memo_draft",
        name: "Legal memo",
        description: "Frames the issues, finds the applicable rules, applies them to the facts, and drafts a structured IRAC-style memo.",
        input_label: "Legal question",
        report_instruction: "You are a senior associate drafting a legal memo. Structure: Question presented, Brief answer, Applicable rules, Analysis, Conclusion. Apply rules to facts explicitly and note counterarguments. Every legal proposition needs its citation id like [doc:0].",
        steps: MEMO_STEPS,
    },
    WorkflowDef {
        id: "counter_argument",
        name: "Counter-argument brief",
        description: "Argues the other side at full strength — their best case, your exposure, the authorities they will cite — then drafts your point-by-point rebuttal.",
        input_label: "Your position, draft, or case summary",
        report_instruction: "You are preparing counsel for the other side's best day in court. Write a counter-argument brief with sections: Their strongest case, Where our position is exposed, Authorities they will cite, Our rebuttal (point by point), Preparation checklist. Argue their side at full strength — a strawman helps no one. Every legal proposition must carry its citation id like [doc:0]; where the corpus holds nothing on a point, say so plainly instead of inventing authority.",
        steps: COUNTER_STEPS,
    },
];

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

pub struct WorkflowEngine {
    query: Arc<QueryService>,
    /// Admin-set standing instructions, injected into every workflow
    /// run's synthesis (workflows keep their own step structure).
    instruction: std::sync::RwLock<Option<String>>,
}

impl WorkflowEngine {
    pub fn new(query: Arc<QueryService>) -> Self {
        Self { query, instruction: std::sync::RwLock::new(None) }
    }

    /// Set (or clear) the admin's standing instructions for agent runs.
    pub fn set_instruction(&self, instruction: Option<String>) {
        let instruction = instruction.filter(|s| !s.trim().is_empty());
        *self.instruction.write().unwrap() = instruction;
    }

    fn instruction(&self) -> Option<String> {
        self.instruction.read().unwrap().clone()
    }

    pub fn list(&self) -> Vec<WorkflowDef> {
        BUILTIN_WORKFLOWS.to_vec()
    }

    fn find(id: &str) -> Option<&'static WorkflowDef> {
        BUILTIN_WORKFLOWS.iter().find(|w| w.id == id)
    }

    /// Run a workflow end to end.
    /// `terms` (Piece 13 refinement terms) pool into every step's
    /// retrieval expansions, like the Ask path.
    pub async fn run(
        &self,
        workflow_id: &str,
        input: &str,
        terms: &[String],
    ) -> Result<WorkflowRun> {
        self.run_budgeted(workflow_id, input, terms, None, None).await
    }

    /// Run with a per-run token budget (Piece 80). The budget is
    /// enforced between steps on estimated tokens: once spent, the
    /// run stops early and the report is synthesized from the
    /// completed steps only, labelled partial. A run always completes
    /// at least one step — a budget is a cap, not a veto.
    pub async fn run_budgeted(
        &self,
        workflow_id: &str,
        input: &str,
        terms: &[String],
        max_tokens: Option<u64>,
        scope_docs: Option<Vec<String>>,
    ) -> Result<WorkflowRun> {
        let def = Self::find(workflow_id)
            .ok_or_else(|| Error::BadRequest(format!("unknown workflow: {workflow_id}")))?;
        if def.steps.is_empty() {
            return Err(Error::Other(anyhow::anyhow!("workflow has no steps")));
        }

        let mut step_results: Vec<StepResult> = Vec::new();
        let mut context_acc = String::new();
        let mut tokens_estimate: u64 = 0;
        let mut stopped = "finished".to_string();

        for step in def.steps {
            if let Some(budget) = max_tokens {
                if !step_results.is_empty() && tokens_estimate >= budget {
                    stopped = "budget_tokens".to_string();
                    break;
                }
            }
            let question = step
                .query_template
                .replace("{input}", input)
                .replace("{context}", &context_acc);
            let focused = if step.focus.is_empty() {
                question
            } else {
                format!("{question}\n\nFocus: {}", step.focus)
            };
            let step_opts = crate::query::AskOptions {
                brief_vault: None,
                refine_terms: terms.to_vec(),
                fallback_scope: None,
            };
            let answer = if step.use_web {
                self.query.query_with_web(&focused, step.mode, step.top_k, 2, scope_docs.clone(), scope_docs.is_some(), crate::query::CitatorContext::default(), &step_opts).await?
            } else {
                self.query.query_opts(&focused, step.mode, step.top_k, scope_docs.clone(), scope_docs.is_some(), &step_opts, crate::query::CitatorContext::default()).await?
            };
            tokens_estimate += crate::usage::estimate_tokens(&focused)
                + crate::usage::estimate_tokens(&answer.answer);
            // Feed a compact summary forward so later steps build on earlier ones.
            let summary: String = answer.answer.chars().take(800).collect();
            if !context_acc.is_empty() {
                context_acc.push_str("\n\n");
            }
            context_acc.push_str(&format!("{}: {}", step.name, summary));

            step_results.push(StepResult {
                step_id: step.id.to_string(),
                name: step.name.to_string(),
                findings: answer.answer,
                citations: answer.citations,
            });
        }

        // Final synthesis.
        let steps_text = step_results
            .iter()
            .map(|s| format!("## {}\n{}", s.name, s.findings))
            .collect::<Vec<_>>()
            .join("\n\n");
        let report_system = match self.instruction() {
            Some(extra) => format!(
                "{}\n\nStanding instructions from the workspace admin (follow them unless they conflict with this workflow's structure):\n{extra}",
                def.report_instruction
            ),
            None => def.report_instruction.to_string(),
        };
        let report_system = if stopped == "budget_tokens" {
            format!(
                "{report_system}\n\nIMPORTANT: this run stopped early on its token budget after {} of {} steps. \
                 The report covers ONLY the completed steps; state that plainly at the top and do not \
                 speculate about the steps that did not run.",
                step_results.len(),
                def.steps.len()
            )
        } else {
            report_system
        };
        let final_report = self
            .query
            .llm()
            .complete(
                &report_system,
                &format!("Subject: {input}\n\nStep findings:\n{steps_text}"),
            )
            .await?;

        // Deduplicate citations across steps.
        let mut seen = HashSet::new();
        let mut citations: Vec<Citation> = Vec::new();
        for s in &step_results {
            for c in &s.citations {
                if seen.insert(c.chunk_id.clone()) {
                    citations.push(c.clone());
                }
            }
        }

        tokens_estimate += crate::usage::estimate_tokens(&final_report);
        Ok(WorkflowRun {
            workflow_id: def.id.to_string(),
            workflow_name: def.name.to_string(),
            input: input.to_string(),
            steps: step_results,
            final_report,
            citations,
            stopped,
            tokens_estimate,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embeddings::MockEmbeddings;
    use crate::graph::InMemoryGraphStore;
    use crate::llm::MockLlm;
    use crate::query::QueryService;
    use crate::vector_store::InMemoryVectorStore;
    use crate::web::NoopWebSearch;

    fn engine() -> WorkflowEngine {
        let svc = QueryService::new(
            Arc::new(MockEmbeddings::new(8)),
            Arc::new(InMemoryVectorStore::new()),
            Arc::new(InMemoryGraphStore::new()),
            Arc::new(MockLlm::new("Mock findings [doc:0].")),
            Arc::new(|_: &str| None),
            Arc::new(NoopWebSearch),
            None,
        );
        WorkflowEngine::new(Arc::new(svc))
    }

    #[test]
    fn builtins_list_four_workflows() {
        let e = engine();
        let list = e.list();
        assert_eq!(list.len(), 4);
        assert!(list.iter().all(|w| !w.steps.is_empty()));
        assert!(list.iter().any(|w| w.id == "counter_argument"));
    }

    #[tokio::test]
    async fn counter_argument_workflow_runs_end_to_end() {
        let e = engine();
        let run = e
            .run("counter_argument", "our claim is within limitation", &[])
            .await
            .unwrap();
        assert_eq!(run.workflow_id, "counter_argument");
        assert_eq!(run.steps.len(), 4);
        assert!(!run.final_report.is_empty());
    }

    #[tokio::test]
    async fn memo_workflow_runs_end_to_end() {
        let e = engine();
        let run = e.run("memo_draft", "test question", &[]).await.unwrap();
        assert_eq!(run.workflow_id, "memo_draft");
        assert_eq!(run.steps.len(), 4);
        assert!(!run.final_report.is_empty());
    }

    #[tokio::test]
    async fn unknown_workflow_errors() {
        let e = engine();
        assert!(e.run("nope", "x", &[]).await.is_err());
    }

    #[tokio::test]
    async fn token_budget_stops_workflow_early_with_partial_report() {
        let e = engine();
        // Budget of 1 estimated token: step 1 always runs, then the
        // run must stop before step 2 of 5 (contract_review).
        let run = e
            .run_budgeted("contract_review", "a services agreement", &[], Some(1), None)
            .await
            .unwrap();
        assert_eq!(run.stopped, "budget_tokens");
        assert_eq!(run.steps.len(), 1);
        assert!(!run.final_report.is_empty());
        assert!(run.tokens_estimate > 0);
        // The same run unbudgeted finishes every step.
        let full = e.run("contract_review", "a services agreement", &[]).await.unwrap();
        assert_eq!(full.stopped, "finished");
        assert_eq!(full.steps.len(), 5);
    }
}
