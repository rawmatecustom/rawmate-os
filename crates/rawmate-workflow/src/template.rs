//! `{{path}}` template resolution and the minimal condition expression language.
//!
//! Templates support dotted paths, numeric indices, and `[start..end]` slices
//! against the run context (`inputs`, `vars`, `steps.<id>.output`). A missing
//! path is a hard error: the engine never sends a literal `{{typo}}` to a tool.
//!
//! Condition expressions are a small boolean language:
//!
//! ```text
//! expr    := or
//! or      := and ("||" and)*
//! and     := not ("&&" not)*
//! not     := "!" not | comparison
//! cmp     := primary (("==" | "!=" | "<" | "<=" | ">" | ">=") primary)?
//! primary := "(" expr ")" | number | string | true | false | null | path
//! ```

use std::cmp::Ordering;

use serde_json::{Map, Value};

use crate::error::EngineError;
use crate::store::RunContext;

/// Resolve a `{{...}}` template against a context root.
///
/// If the whole string is one expression, the resolved JSON type is preserved
/// (so `"{{inputs.limit}}"` can yield a number). Otherwise expressions are
/// interpolated into a string (objects/arrays become JSON).
pub fn resolve_template(template: &str, root: &Value) -> Result<Value, EngineError> {
    if template.len() > 4 && template.starts_with("{{") && template.ends_with("}}") {
        let inner = &template[2..template.len() - 2];
        if !inner.contains("{{") && !inner.contains("}}") {
            return resolve_path_expr(inner.trim(), root);
        }
    }

    let bytes: Vec<char> = template.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == '{' && i + 1 < bytes.len() && bytes[i + 1] == '{' {
            let start = i + 2;
            let mut j = start;
            let mut closed = None;
            while j < bytes.len() {
                if bytes[j] == '}' && j + 1 < bytes.len() && bytes[j + 1] == '}' {
                    closed = Some(j);
                    break;
                }
                j += 1;
            }
            let end = closed.ok_or_else(|| {
                EngineError::Template("unterminated '{{}}' expression in template".into())
            })?;
            let expr: String = bytes[start..end].iter().collect();
            let value = resolve_path_expr(expr.trim(), root)?;
            out.push_str(&interpolation_text(&value));
            i = end + 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(Value::String(out))
}

fn interpolation_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_string()),
    }
}

/// Recursively resolve strings inside an args/object/array value.
pub fn resolve_value(value: &Value, root: &Value) -> Result<Value, EngineError> {
    match value {
        Value::String(s) => resolve_template(s, root),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(resolve_value(item, root)?);
            }
            Ok(Value::Array(out))
        }
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), resolve_value(v, root)?);
            }
            Ok(Value::Object(out))
        }
        other => Ok(other.clone()),
    }
}

fn resolve_path_expr(expr: &str, root: &Value) -> Result<Value, EngineError> {
    let segs = parse_path(expr)?;
    resolve_path(&segs, expr, root)
}

fn resolve_path(segs: &[PathSeg], display: &str, root: &Value) -> Result<Value, EngineError> {
    let mut current: Value = root.clone();
    for seg in segs {
        current = match seg {
            PathSeg::Key(key) => current
                .get(key)
                .ok_or_else(|| missing_key(display, key))?
                .clone(),
            PathSeg::Index(index) => current
                .as_array()
                .and_then(|items| items.get(*index))
                .ok_or_else(|| {
                    EngineError::Template(format!(
                        "cannot resolve '{{{{{display}}}}}': index {index} out of bounds"
                    ))
                })?
                .clone(),
            PathSeg::Slice(start, end) => {
                let items = current.as_array().ok_or_else(|| {
                    EngineError::Template(format!(
                        "cannot resolve '{{{{{display}}}}}': slice target is not an array"
                    ))
                })?;
                let len = items.len();
                let start = (*start).min(len);
                let end = (*end).clamp(start, len);
                Value::Array(items[start..end].to_vec())
            }
        };
    }
    Ok(current)
}

fn missing_key(path: &str, key: &str) -> EngineError {
    EngineError::Template(format!(
        "cannot resolve '{{{{{}}}}}': key '{key}' not found",
        path
    ))
}

// ---------------------------------------------------------------- paths

#[derive(Debug, Clone, PartialEq, Eq)]
enum PathSeg {
    Key(String),
    Index(usize),
    Slice(usize, usize),
}

fn parse_path(input: &str) -> Result<Vec<PathSeg>, EngineError> {
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    let mut segs = Vec::new();

    loop {
        let start = i;
        while i < chars.len() && chars[i] != '.' && chars[i] != '[' {
            i += 1;
        }
        let key: String = chars[start..i].iter().collect();
        if key.is_empty() {
            return Err(EngineError::Template(format!(
                "invalid path '{input}': expected a field name"
            )));
        }
        segs.push(PathSeg::Key(key));

        if i < chars.len() && chars[i] == '.' {
            i += 1;
            if i < chars.len() && chars[i] == '[' {
                return Err(EngineError::Template(format!(
                    "invalid path '{input}': expected a field after '.'"
                )));
            }
            continue;
        }
        if i < chars.len() && chars[i] == '[' {
            i += 1;
            let content_start = i;
            while i < chars.len() && chars[i] != ']' {
                i += 1;
            }
            if i >= chars.len() {
                return Err(EngineError::Template(format!(
                    "invalid path '{input}': unclosed '['"
                )));
            }
            let content: String = chars[content_start..i].iter().collect();
            i += 1;
            let content = content.trim();
            if let Some((start, end)) = content.split_once("..") {
                let start = parse_index(start.trim(), input)?;
                let end = parse_index(end.trim(), input)?;
                segs.push(PathSeg::Slice(start, end));
            } else {
                segs.push(PathSeg::Index(parse_index(content, input)?));
            }
            if i >= chars.len() {
                break;
            }
            continue;
        }
        break;
    }

    Ok(segs)
}

fn parse_index(raw: &str, input: &str) -> Result<usize, EngineError> {
    if raw.is_empty() {
        return Err(EngineError::Template(format!(
            "invalid path '{input}': empty index"
        )));
    }
    raw.parse::<usize>().map_err(|_| {
        EngineError::Template(format!(
            "invalid path '{input}': '{raw}' is not a non-negative integer"
        ))
    })
}

// ---------------------------------------------------------------- conditions

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Number(f64),
    Str(String),
    Bool(bool),
    Null,
    Path(Vec<PathSeg>),
    And,
    Or,
    Not,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    LParen,
    RParen,
}

fn lex(input: &str) -> Result<Vec<Token>, EngineError> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        match c {
            '&' => {
                if chars.get(i + 1) == Some(&'&') {
                    tokens.push(Token::And);
                    i += 2;
                } else {
                    return Err(EngineError::Template("expected '&&' at '&'".into()));
                }
            }
            '|' => {
                if chars.get(i + 1) == Some(&'|') {
                    tokens.push(Token::Or);
                    i += 2;
                } else {
                    return Err(EngineError::Template("expected '||' at '|'".into()));
                }
            }
            '=' => {
                if chars.get(i + 1) == Some(&'=') {
                    tokens.push(Token::Eq);
                    i += 2;
                } else {
                    return Err(EngineError::Template("expected '==' at '='".into()));
                }
            }
            '!' => {
                if chars.get(i + 1) == Some(&'=') {
                    tokens.push(Token::Ne);
                    i += 2;
                } else {
                    tokens.push(Token::Not);
                    i += 1;
                }
            }
            '<' => {
                if chars.get(i + 1) == Some(&'=') {
                    tokens.push(Token::Le);
                    i += 2;
                } else {
                    tokens.push(Token::Lt);
                    i += 1;
                }
            }
            '>' => {
                if chars.get(i + 1) == Some(&'=') {
                    tokens.push(Token::Ge);
                    i += 2;
                } else {
                    tokens.push(Token::Gt);
                    i += 1;
                }
            }
            '(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            ')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            '"' | '\'' => {
                let quote = c;
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < chars.len() {
                    match chars[i] {
                        '\\' if i + 1 < chars.len() => {
                            let escaped = chars[i + 1];
                            s.push(match escaped {
                                'n' => '\n',
                                't' => '\t',
                                'r' => '\r',
                                other => other,
                            });
                            i += 2;
                        }
                        c if c == quote => {
                            closed = true;
                            i += 1;
                            break;
                        }
                        other => {
                            s.push(other);
                            i += 1;
                        }
                    }
                }
                if !closed {
                    return Err(EngineError::Template(
                        "unterminated string in condition".into(),
                    ));
                }
                tokens.push(Token::Str(s));
            }
            '-' if chars
                .get(i + 1)
                .map(|d| d.is_ascii_digit())
                .unwrap_or(false) =>
            {
                let (number, next) = parse_number(&chars, i)?;
                tokens.push(Token::Number(number));
                i = next;
            }
            c if c.is_ascii_digit() => {
                let (number, next) = parse_number(&chars, i)?;
                tokens.push(Token::Number(number));
                i = next;
            }
            c if c.is_alphabetic() || c == '_' => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_alphanumeric()
                        || chars[i] == '_'
                        || chars[i] == '-'
                        || chars[i] == '.'
                        || chars[i] == '['
                        || chars[i] == ']')
                {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                match word.as_str() {
                    "true" => tokens.push(Token::Bool(true)),
                    "false" => tokens.push(Token::Bool(false)),
                    "null" => tokens.push(Token::Null),
                    _ => {
                        let segs = parse_path(&word)?;
                        tokens.push(Token::Path(segs));
                    }
                }
            }
            other => {
                return Err(EngineError::Template(format!(
                    "unexpected character '{other}' in condition"
                )));
            }
        }
    }

    Ok(tokens)
}

fn parse_number(chars: &[char], start: usize) -> Result<(f64, usize), EngineError> {
    let mut i = start;
    if chars[i] == '-' {
        i += 1;
    }
    let digits_start = i;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    let mut text: String = chars[digits_start..i].iter().collect();
    if i < chars.len() && chars[i] == '.' {
        i += 1;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        text.push('.');
        text.push_str(&chars[digits_start..i].iter().collect::<String>());
        // rebuild properly below
        text = chars[start..i].iter().collect();
    }
    if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
        i += 1;
        if i < chars.len() && (chars[i] == '+' || chars[i] == '-') {
            i += 1;
        }
        let exp_start = i;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return Err(EngineError::Template(
                "invalid exponent in condition number".into(),
            ));
        }
        text.push('e');
        text.push_str(&chars[start..i].iter().collect::<String>());
    }
    let value: f64 = text
        .parse()
        .map_err(|_| EngineError::Template("invalid number in condition".into()))?;
    Ok((value, i))
}

struct Parser<'a> {
    tokens: Vec<Token>,
    pos: usize,
    root: &'a Value,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn bump(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.pos).cloned();
        if token.is_some() {
            self.pos += 1;
        }
        token
    }

    fn parse_or(&mut self) -> Result<Value, EngineError> {
        let mut left = self.parse_and()?;
        while matches!(self.peek(), Some(Token::Or)) {
            self.bump();
            let right = self.parse_and()?;
            left = boolean_binop("||", left, right)?;
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Value, EngineError> {
        let mut left = self.parse_not()?;
        while matches!(self.peek(), Some(Token::And)) {
            self.bump();
            let right = self.parse_not()?;
            left = boolean_binop("&&", left, right)?;
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Value, EngineError> {
        if matches!(self.peek(), Some(Token::Not)) {
            self.bump();
            let value = self.parse_not()?;
            return match value {
                Value::Bool(v) => Ok(Value::Bool(!v)),
                other => Err(EngineError::Template(format!(
                    "'!' requires a boolean, got {other}"
                ))),
            };
        }
        self.parse_comparison()
    }

    fn parse_comparison(&mut self) -> Result<Value, EngineError> {
        let left = self.parse_primary()?;
        let op = match self.peek() {
            Some(Token::Eq) => Token::Eq,
            Some(Token::Ne) => Token::Ne,
            Some(Token::Lt) => Token::Lt,
            Some(Token::Le) => Token::Le,
            Some(Token::Gt) => Token::Gt,
            Some(Token::Ge) => Token::Ge,
            _ => return Ok(left),
        };
        self.bump();
        let right = self.parse_primary()?;
        compare(&op, &left, &right)
    }

    fn parse_primary(&mut self) -> Result<Value, EngineError> {
        match self.bump() {
            Some(Token::LParen) => {
                let value = self.parse_or()?;
                match self.bump() {
                    Some(Token::RParen) => Ok(value),
                    _ => Err(EngineError::Template("missing ')' in condition".into())),
                }
            }
            Some(Token::Number(n)) => {
                let number = serde_json::Number::from_f64(n)
                    .ok_or_else(|| EngineError::Template("number out of range".into()))?;
                Ok(Value::Number(number))
            }
            Some(Token::Str(s)) => Ok(Value::String(s)),
            Some(Token::Bool(b)) => Ok(Value::Bool(b)),
            Some(Token::Null) => Ok(Value::Null),
            Some(Token::Path(segs)) => resolve_path(&segs, "<expression>", self.root),
            Some(other) => Err(EngineError::Template(format!(
                "unexpected token in condition: {other:?}"
            ))),
            None => Err(EngineError::Template("unexpected end of condition".into())),
        }
    }
}

fn boolean_binop(op: &str, left: Value, right: Value) -> Result<Value, EngineError> {
    match (left, right) {
        (Value::Bool(l), Value::Bool(r)) => Ok(Value::Bool(match op {
            "&&" => l && r,
            "||" => l || r,
            _ => unreachable!(),
        })),
        _ => Err(EngineError::Template(format!(
            "'{op}' operands must be booleans"
        ))),
    }
}

fn compare(op: &Token, left: &Value, right: &Value) -> Result<Value, EngineError> {
    match op {
        Token::Eq => Ok(Value::Bool(left == right)),
        Token::Ne => Ok(Value::Bool(left != right)),
        Token::Lt | Token::Le | Token::Gt | Token::Ge => {
            let ordering = compare_values(left, right).ok_or_else(|| {
                EngineError::Template(format!(
                    "cannot compare {} with {} using ordering",
                    json_short(left),
                    json_short(right)
                ))
            })?;
            Ok(Value::Bool(match op {
                Token::Lt => ordering == Ordering::Less,
                Token::Le => ordering != Ordering::Greater,
                Token::Gt => ordering == Ordering::Greater,
                Token::Ge => ordering != Ordering::Less,
                _ => unreachable!(),
            }))
        }
        Token::And | Token::Or | Token::Not => {
            unreachable!("boolean ops are handled in the parser")
        }
        _ => unreachable!("comparison op matched incorrectly"),
    }
}

fn compare_values(left: &Value, right: &Value) -> Option<Ordering> {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => a.as_f64().partial_cmp(&b.as_f64()),
        (Value::String(a), Value::String(b)) => Some(a.cmp(b)),
        _ => None,
    }
}

fn json_short(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Evaluate a condition expression against a context root.
pub fn evaluate_condition(expr: &str, root: &Value) -> Result<bool, EngineError> {
    let expr = expr.trim();
    if expr.is_empty() {
        return Err(EngineError::Template("empty condition expression".into()));
    }
    let tokens = lex(expr)?;
    let mut parser = Parser {
        tokens,
        pos: 0,
        root,
    };
    let value = parser.parse_or()?;
    if parser.pos != parser.tokens.len() {
        return Err(EngineError::Template(format!(
            "unexpected trailing tokens in condition '{}': {:?}",
            expr, parser.tokens[parser.pos]
        )));
    }
    match value {
        Value::Bool(b) => Ok(b),
        Value::String(s) if s == "true" => Ok(true),
        Value::String(s) if s == "false" => Ok(false),
        other => Err(EngineError::Template(format!(
            "condition '{}' did not evaluate to a boolean (got {})",
            expr,
            json_short(&other)
        ))),
    }
}

/// Build the lookup root used by templates/conditions from a run context.
pub fn context_root(context: &RunContext) -> Value {
    let mut steps = Map::new();
    for (step_id, output) in &context.steps {
        steps.insert(
            step_id.clone(),
            Value::Object({
                let mut map = Map::new();
                map.insert("output".into(), output.output.clone());
                map.insert(
                    "status".into(),
                    serde_json::to_value(output.status).unwrap_or(Value::Null),
                );
                map.insert("attempt".into(), Value::from(output.attempt));
                map
            }),
        );
    }
    Value::Object({
        let mut root = Map::new();
        root.insert("inputs".into(), context.inputs.clone());
        root.insert("steps".into(), Value::Object(steps));
        root.insert(
            "vars".into(),
            Value::Object(
                context
                    .vars
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            ),
        );
        root
    })
}
