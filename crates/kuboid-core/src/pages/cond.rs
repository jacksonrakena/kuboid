//! Conditions of `when` / `unless`.
//!
//! ```text
//! condition = path                      ; truthy: not missing, null, false, 0, "", [] or {}
//!           | path "exists"             ; present and not null (`false`, `0` and `{}` exist)
//!           | path op operand
//! op        = "==" | "!=" | ">" | ">=" | "<" | "<="
//! operand   = path                      ; starts with `.` or `$`
//!           | quoted                    ; "two words"
//!           | 1*char                    ; the rest of the line, as text
//! ```
//!
//! The left path and the operator are separated by spaces. `==` and `!=` compare as numbers
//! when both sides are numbers and as text otherwise (`true`, `3` and `"Pending"` are compared
//! as they print); a missing left side equals nothing, so `!=` holds. The ordering operators
//! hold only between two numbers. A `[*]` path holds when any of its values does.
//!
//! `when` takes one condition, a list (all must hold) or `{any: [...]}` (one must hold);
//! `unless` is the same, negated.

use serde_json::Value as Json;

use super::def::CondDef;
use super::path::{Found, ParseError, Path};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Op {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Operand {
    Path(Path),
    Literal(String),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Test {
    Truthy(Path),
    Exists(Path),
    Compare { left: Path, op: Op, right: Operand },
}

/// A scalar as it is compared: strings verbatim, numbers and booleans printed, anything else
/// as compact JSON.
fn text(value: &Json) -> String {
    match value {
        Json::String(s) => s.clone(),
        Json::Null => String::new(),
        other => other.to_string(),
    }
}

fn number(text: &str) -> Option<f64> {
    text.trim().parse::<f64>().ok().filter(|n| n.is_finite())
}

impl Test {
    pub fn parse(source: &str) -> Result<Test, ParseError> {
        let trimmed = source.trim();
        let lead = source.len() - source.trim_start().len();
        // The left path ends at the first space outside a quoted name.
        let mut quoted = false;
        let mut escaped = false;
        let mut end = trimmed.len();
        for (at, c) in trimmed.char_indices() {
            match c {
                _ if escaped => escaped = false,
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                c if c.is_whitespace() && !quoted => {
                    end = at;
                    break;
                }
                _ => {}
            }
        }
        let left = Path::parse_at(&trimmed[..end], lead)?;
        let rest = trimmed[end..].trim_start();
        let column = |at: usize| lead + trimmed[..at].chars().count() + 1;
        let rest_at = trimmed.len() - rest.len();
        if rest.is_empty() {
            return Ok(Test::Truthy(left));
        }
        if rest == "exists" {
            return Ok(Test::Exists(left));
        }
        let ops = [("==", Op::Eq), ("!=", Op::Ne), (">=", Op::Ge), ("<=", Op::Le), (">", Op::Gt), ("<", Op::Lt)];
        let Some((token, op)) = ops.into_iter().find(|(token, _)| rest.starts_with(token)) else {
            return Err(ParseError {
                column: column(rest_at),
                message: "expected `==`, `!=`, `>`, `>=`, `<`, `<=` or `exists` after the path".into(),
            });
        };
        let operand = rest[token.len()..].trim();
        let operand_at = trimmed.len() - rest[token.len()..].trim_start().len();
        if operand.is_empty() {
            return Err(ParseError {
                column: column(trimmed.len()),
                message: format!("expected a value or a path after `{token}`"),
            });
        }
        let right = if operand.starts_with('.') || operand.starts_with('$') {
            Operand::Path(Path::parse_at(operand, lead + trimmed[..operand_at].chars().count())?)
        } else if operand.len() >= 2 && operand.starts_with('"') && operand.ends_with('"') {
            Operand::Literal(operand[1..operand.len() - 1].replace("\\\"", "\"").replace("\\\\", "\\"))
        } else {
            Operand::Literal(operand.to_owned())
        };
        Ok(Test::Compare { left, op, right })
    }

    pub fn holds(&self, scope: &Json, root: &Json) -> bool {
        match self {
            Test::Truthy(path) => path.eval(scope, root).truthy(),
            Test::Exists(path) => match path.eval(scope, root) {
                Found::Nothing => false,
                Found::One(value) => !value.is_null(),
                Found::Many(values) => !values.is_empty(),
            },
            Test::Compare { left, op, right } => {
                let texts =
                    |found: Found| found.all().into_iter().filter(|v| !v.is_null()).map(text).collect::<Vec<_>>();
                let left = texts(left.eval(scope, root));
                let right = match right {
                    Operand::Path(path) => texts(path.eval(scope, root)),
                    Operand::Literal(literal) => vec![literal.clone()],
                };
                let equal = |l: &str, r: &str| match (number(l), number(r)) {
                    (Some(l), Some(r)) => l == r,
                    _ => l == r,
                };
                let ordered = |holds: fn(f64, f64) -> bool| {
                    left.iter().any(|l| {
                        right.iter().any(|r| matches!((number(l), number(r)), (Some(l), Some(r)) if holds(l, r)))
                    })
                };
                let any_equal = || left.iter().any(|l| right.iter().any(|r| equal(l, r)));
                match op {
                    Op::Eq => any_equal(),
                    Op::Ne => !any_equal(),
                    Op::Gt => ordered(|l, r| l > r),
                    Op::Ge => ordered(|l, r| l >= r),
                    Op::Lt => ordered(|l, r| l < r),
                    Op::Le => ordered(|l, r| l <= r),
                }
            }
        }
    }
}

/// A compiled `when` or `unless`.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Rule {
    All(Vec<Test>),
    Any(Vec<Test>),
}

impl Rule {
    /// Compiles `def`; `Err` carries the index of the failing condition within a list.
    pub fn compile(def: &CondDef) -> Result<Rule, (Option<usize>, ParseError)> {
        let tests = |items: &[String]| -> Result<Vec<Test>, (Option<usize>, ParseError)> {
            items.iter().enumerate().map(|(at, item)| Test::parse(item).map_err(|e| (Some(at), e))).collect()
        };
        match def {
            CondDef::One(one) => Ok(Rule::All(vec![Test::parse(one).map_err(|e| (None, e))?])),
            CondDef::All(all) => Ok(Rule::All(tests(all)?)),
            CondDef::Any { any } => Ok(Rule::Any(tests(any)?)),
        }
    }

    pub fn holds(&self, scope: &Json, root: &Json) -> bool {
        match self {
            Rule::All(tests) => tests.iter().all(|test| test.holds(scope, root)),
            Rule::Any(tests) => tests.iter().any(|test| test.holds(scope, root)),
        }
    }
}

/// `when` / `unless` of a section, field, badge, bar or related entry.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Cond {
    pub when: Option<Rule>,
    pub unless: Option<Rule>,
}

impl Cond {
    pub fn passes(&self, scope: &Json, root: &Json) -> bool {
        self.when.as_ref().is_none_or(|rule| rule.holds(scope, root))
            && !self.unless.as_ref().is_some_and(|rule| rule.holds(scope, root))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn holds(condition: &str, value: &Json) -> bool {
        Test::parse(condition).unwrap_or_else(|e| panic!("{condition}: {e}")).holds(value, value)
    }

    fn object() -> Json {
        json!({
            "metadata": {"generation": 5, "annotations": {"example.com/default": "false"}},
            "spec": {"type": "LoadBalancer", "clusterIP": "None", "replicas": 3, "paused": false,
                     "dataStream": {}, "strategy": {"type": "On Delete"}, "ports": [{"port": 80}, {"port": 443}]},
            "status": {"observedGeneration": 4, "phase": "Pending",
                       "conditions": [{"type": "Ready", "status": "True"}, {"type": "Synced", "status": "False"}]}
        })
    }

    #[test]
    fn truthiness_presence_and_comparisons() {
        let o = object();
        // A bare path is the truthiness test it always was.
        assert!(holds(".spec.replicas", &o) && !holds(".spec.paused", &o) && !holds(".spec.dataStream", &o));
        assert!(!holds(".spec.nope", &o));
        // Presence: an empty map and an explicit false exist; a missing field and null do not.
        assert!(holds(".spec.dataStream exists", &o) && holds(".spec.paused exists", &o));
        assert!(!holds(".spec.nope exists", &o));
        assert!(!holds(".x exists", &json!({"x": null})));
        // Equality, as the values print.
        assert!(holds(".status.phase == Pending", &o) && !holds(".status.phase == Bound", &o));
        assert!(holds(".status.phase != Bound", &o) && !holds(".status.phase != Pending", &o));
        assert!(holds(".spec.clusterIP == None", &o));
        assert!(holds(".spec.paused == false", &o), "an explicit false, as opposed to absent");
        assert!(!holds(".spec.nope == false", &o) && holds(".spec.nope != false", &o), "missing equals nothing");
        assert!(holds(r#".metadata.annotations."example.com/default" == false"#, &o), "the string \"false\"");
        assert!(holds(r#".spec.strategy.type == "On Delete""#, &o) && holds(".spec.strategy.type == On Delete", &o));
        assert!(holds(".status.conditions[type=Ready].status == True", &o));
        assert!(!holds(".status.conditions[type=Synced].status == True", &o));
        // Numbers compare as numbers, in both directions and against another field.
        assert!(
            holds(".spec.replicas == 3.0", &o) && holds(".spec.replicas > 2", &o) && holds(".spec.replicas >= 3", &o)
        );
        assert!(!holds(".spec.replicas < 3", &o) && holds(".spec.replicas <= 3", &o));
        assert!(holds(".status.observedGeneration != .metadata.generation", &o));
        assert!(holds(".status.observedGeneration < .metadata.generation", &o));
        assert!(!holds(".status.observedGeneration == $.metadata.generation", &o));
        assert!(!holds(".status.phase > 3", &o), "ordering needs numbers on both sides");
        // `[*]`: any value.
        assert!(holds(".spec.ports[*].port == 443", &o) && !holds(".spec.ports[*].port == 8080", &o));
        assert!(holds(".spec.ports[*].port != 8080", &o) && !holds(".spec.ports[*].port != 80", &o));
    }

    #[test]
    fn rules_combine_conditions() {
        let o = object();
        let rule = |def: CondDef| Rule::compile(&def).expect("valid").holds(&o, &o);
        assert!(rule(CondDef::One(".spec.replicas".into())));
        assert!(rule(CondDef::All(vec![".spec.replicas".into(), ".status.phase == Pending".into()])));
        assert!(!rule(CondDef::All(vec![".spec.replicas".into(), ".spec.paused".into()])));
        assert!(rule(CondDef::Any { any: vec![".spec.paused".into(), ".spec.replicas".into()] }));
        assert!(!rule(CondDef::Any { any: vec![".spec.paused".into(), ".spec.nope".into()] }));
        let both = Cond {
            when: Rule::compile(&CondDef::One(".spec.replicas".into())).ok(),
            unless: Rule::compile(&CondDef::One(".status.phase == Pending".into())).ok(),
        };
        assert!(!both.passes(&o, &o));
        assert!(Cond::default().passes(&o, &o));
    }

    #[test]
    fn errors_say_where() {
        let error = |text: &str| Test::parse(text).expect_err(text);
        assert_eq!(error(".a = b").column, 4);
        assert!(error(".a = b").message.starts_with("expected `==`"));
        assert_eq!(error(".a ==").message, "expected a value or a path after `==`");
        assert!(error("a == b").message.starts_with("a path starts with"));
        assert_eq!(error(".a == .b..c").column, 10);
        let (at, _) = Rule::compile(&CondDef::All(vec![".a".into(), ".b ~ c".into()])).expect_err("invalid");
        assert_eq!(at, Some(1));
    }
}
