//! Arithmetic over options, compared with a number or another expression:
//! `(BadgeSellerMinItems + BadgeSellerMaxItems) / 2 * (MinPonCost + MaxPonCost) / 2 > 1125`.
//!
//! An expression has numbers, option names, `+ - * /`, parentheses, `min(..)` and `max(..)`,
//! and one comparison: `>`, `>=`, `<`, `<=`, `==` or `!=`.
//!
//! An option a YAML doesn't set has its default. One that can roll more than one value
//! (weights, `random`, `random-range-..`) could be any of them, and the comparison holds when it
//! could hold for one combination of the options' values. The values a weighted option or a
//! choice could roll are tried one by one. A range it could roll stands for every number in it
//! at once, which can be true of a YAML that can't roll what makes it so: `r * 2 == 3` for a
//! whole number `r` from 1 to 10, or `r - r > 0`.

use std::collections::HashMap;

use saphyr::{ScalarOwned as Scalar, YamlOwned as Value};

use crate::options::{GameOptions, OptionDefault, OptionKind, OptionValues};
use crate::rules::{parse_random, yaml_value_as_i64};

/// How long an expression can be
pub const MAX_EXPRESSION_LEN: usize = 1000;

/// How deep parentheses and functions can be nested
const MAX_DEPTH: usize = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comparison {
    Greater,
    GreaterOrEqual,
    Less,
    LessOrEqual,
    Equal,
    NotEqual,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Number(f64),
    Option(String),
    Neg(Box<Expr>),
    Add(Box<Expr>, Box<Expr>),
    Sub(Box<Expr>, Box<Expr>),
    Mul(Box<Expr>, Box<Expr>),
    Div(Box<Expr>, Box<Expr>),
    Min(Vec<Expr>),
    Max(Vec<Expr>),
}

/// An expression compared with another
#[derive(Clone, Debug, PartialEq)]
pub struct Condition {
    pub left: Expr,
    pub comparison: Comparison,
    pub right: Expr,
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Number(f64),
    Name(String),
    Plus,
    Minus,
    Star,
    Slash,
    Open,
    Close,
    Comma,
    Compare(Comparison),
}

fn tokenize(text: &str) -> Result<Vec<Token>, String> {
    let mut tokens = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some(&(start, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        if c.is_ascii_digit() || c == '.' {
            let mut end = start;
            while let Some(&(i, c)) = chars.peek() {
                if !(c.is_ascii_digit() || c == '.') {
                    break;
                }
                end = i + c.len_utf8();
                chars.next();
            }
            let number = &text[start..end];
            let parsed = number
                .parse::<f64>()
                .map_err(|_| format!("\"{number}\" isn't a number"))?;
            tokens.push(Token::Number(parsed));
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let mut end = start;
            while let Some(&(i, c)) = chars.peek() {
                if !(c.is_alphanumeric() || c == '_') {
                    break;
                }
                end = i + c.len_utf8();
                chars.next();
            }
            tokens.push(Token::Name(text[start..end].to_string()));
            continue;
        }

        chars.next();
        let next_is_equal = chars.peek().is_some_and(|&(_, c)| c == '=');
        let token = match c {
            '+' => Token::Plus,
            '-' => Token::Minus,
            '*' => Token::Star,
            '/' => Token::Slash,
            '(' => Token::Open,
            ')' => Token::Close,
            ',' => Token::Comma,
            '>' | '<' | '=' | '!' => {
                if next_is_equal {
                    chars.next();
                }
                Token::Compare(match (c, next_is_equal) {
                    ('>', false) => Comparison::Greater,
                    ('>', true) => Comparison::GreaterOrEqual,
                    ('<', false) => Comparison::Less,
                    ('<', true) => Comparison::LessOrEqual,
                    ('=', true) => Comparison::Equal,
                    ('!', true) => Comparison::NotEqual,
                    ('=', false) => return Err("Compare with \"==\", not \"=\"".into()),
                    _ => return Err("\"!\" only comes in \"!=\"".into()),
                })
            }
            _ => return Err(format!("Unexpected \"{c}\"")),
        };
        tokens.push(token);
    }
    Ok(tokens)
}

struct Parser {
    tokens: Vec<Token>,
    position: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.position)
    }

    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.position).cloned();
        self.position += 1;
        token
    }

    fn expect(&mut self, token: Token, what: &str) -> Result<(), String> {
        if self.peek() == Some(&token) {
            self.position += 1;
            Ok(())
        } else {
            Err(format!("Expected {what}"))
        }
    }

    fn nested<T>(
        &mut self,
        parse: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("The expression is nested too deep".into());
        }
        let parsed = parse(self);
        self.depth -= 1;
        parsed
    }

    fn sum(&mut self) -> Result<Expr, String> {
        let mut expr = self.term()?;
        loop {
            match self.peek() {
                Some(Token::Plus) => {
                    self.next();
                    expr = Expr::Add(Box::new(expr), Box::new(self.term()?));
                }
                Some(Token::Minus) => {
                    self.next();
                    expr = Expr::Sub(Box::new(expr), Box::new(self.term()?));
                }
                _ => return Ok(expr),
            }
        }
    }

    fn term(&mut self) -> Result<Expr, String> {
        let mut expr = self.unary()?;
        loop {
            match self.peek() {
                Some(Token::Star) => {
                    self.next();
                    expr = Expr::Mul(Box::new(expr), Box::new(self.unary()?));
                }
                Some(Token::Slash) => {
                    self.next();
                    expr = Expr::Div(Box::new(expr), Box::new(self.unary()?));
                }
                _ => return Ok(expr),
            }
        }
    }

    fn unary(&mut self) -> Result<Expr, String> {
        if self.peek() == Some(&Token::Minus) {
            self.next();
            return self.nested(|p| Ok(Expr::Neg(Box::new(p.unary()?))));
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr, String> {
        match self.next() {
            Some(Token::Number(n)) => Ok(Expr::Number(n)),
            Some(Token::Open) => self.nested(|p| {
                let expr = p.sum()?;
                p.expect(Token::Close, "\")\"")?;
                Ok(expr)
            }),
            Some(Token::Name(name)) if self.peek() == Some(&Token::Open) => {
                self.next();
                let args = self.nested(|p| {
                    let mut args = vec![p.sum()?];
                    while p.peek() == Some(&Token::Comma) {
                        p.next();
                        args.push(p.sum()?);
                    }
                    p.expect(Token::Close, "\")\" after the function's arguments")?;
                    Ok(args)
                })?;
                match name.as_str() {
                    "min" => Ok(Expr::Min(args)),
                    "max" => Ok(Expr::Max(args)),
                    _ => Err(format!(
                        "There's no function \"{name}\", there are min and max"
                    )),
                }
            }
            Some(Token::Name(name)) => Ok(Expr::Option(name)),
            Some(token) => Err(format!("Unexpected {}", describe(&token))),
            None => Err("The expression ends too early".into()),
        }
    }
}

fn describe(token: &Token) -> &'static str {
    match token {
        Token::Number(_) => "number",
        Token::Name(_) => "option",
        Token::Plus => "\"+\"",
        Token::Minus => "\"-\"",
        Token::Star => "\"*\"",
        Token::Slash => "\"/\"",
        Token::Open => "\"(\"",
        Token::Close => "\")\"",
        Token::Comma => "\",\"",
        Token::Compare(_) => "comparison",
    }
}

/// Reads an expression, which compares once
pub fn parse(text: &str) -> Result<Condition, String> {
    if text.chars().count() > MAX_EXPRESSION_LEN {
        return Err(format!(
            "Expressions can't be longer than {MAX_EXPRESSION_LEN} characters"
        ));
    }
    let mut parser = Parser {
        tokens: tokenize(text)?,
        position: 0,
        depth: 0,
    };
    if parser.tokens.is_empty() {
        return Err("The expression is empty".into());
    }

    let left = parser.sum()?;
    let comparison = match parser.next() {
        Some(Token::Compare(comparison)) => comparison,
        None => return Err("The expression needs a comparison, like \"> 100\"".into()),
        Some(token) => return Err(format!("Unexpected {}", describe(&token))),
    };
    let right = parser.sum()?;
    match parser.next() {
        None => Ok(Condition {
            left,
            comparison,
            right,
        }),
        Some(Token::Compare(_)) => Err("An expression compares once".into()),
        Some(token) => Err(format!("Unexpected {}", describe(&token))),
    }
}

/// How many combinations of the values options could have are tried one by one, and how much
/// work that can be: combinations times the size of the expression, about a millisecond. Past
/// that, each option stands for every value from its lowest to its highest at once.
const MAX_COMBINATIONS: usize = 4096;
const MAX_WORK: usize = 50_000;

/// Every value from `low` to `high`
#[derive(Clone, Copy, Debug, PartialEq)]
struct Interval {
    low: f64,
    high: f64,
}

impl Interval {
    fn exactly(n: f64) -> Self {
        Self { low: n, high: n }
    }

    fn of(a: f64, b: f64) -> Self {
        Self {
            low: a.min(b),
            high: a.max(b),
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            low: self.low.min(other.low),
            high: self.high.max(other.high),
        }
    }

    fn corners(self, other: Self, op: impl Fn(f64, f64) -> f64) -> Self {
        let values = [
            op(self.low, other.low),
            op(self.low, other.high),
            op(self.high, other.low),
            op(self.high, other.high),
        ];
        Self {
            low: values.into_iter().fold(f64::INFINITY, f64::min),
            high: values.into_iter().fold(f64::NEG_INFINITY, f64::max),
        }
    }
}

/// What an option of the YAML could be: values, and spans of values it could roll. `None` when
/// it has no number.
fn option_values(
    name: &str,
    game_yaml: &Value,
    options: Option<&GameOptions>,
) -> Option<Vec<Interval>> {
    let option = options.and_then(|options| options.get(name));
    let Some(val) = game_yaml.as_mapping_get(name) else {
        return default_values(option?);
    };

    if let Some(map) = val.as_mapping()
        && !map.is_empty()
        && map.iter().all(|(_, weight)| weight.as_integer().is_some())
    {
        // What it could roll. A value without a number is left out, like a check of an option
        // passes when one of the values it could roll does.
        let mut rolled = Vec::new();
        for (key, weight) in map {
            if weight.as_integer().is_some_and(|w| w > 0) {
                rolled.extend(value_values(key, option).unwrap_or_default());
            }
        }
        return (!rolled.is_empty()).then_some(rolled);
    }

    value_values(val, option)
}

/// What a YAML that doesn't set the option has
fn default_values(option: &OptionValues) -> Option<Vec<Interval>> {
    match option.default.as_ref()? {
        OptionDefault::Number(n) => Some(vec![Interval::exactly(*n as f64)]),
        OptionDefault::Random(text) => {
            value_values(&Value::Value(Scalar::String(text.clone())), Some(option))
        }
    }
}

fn value_values(val: &Value, option: Option<&OptionValues>) -> Option<Vec<Interval>> {
    if let Some(bounds) = parse_random(val, option.is_some()) {
        return match bounds {
            Some((low, high)) => Some(split_at_0(low, high)),
            // Anything the option can be
            None => {
                let option = option?;
                match option.kind {
                    OptionKind::Toggle => {
                        Some(vec![Interval::exactly(0.0), Interval::exactly(1.0)])
                    }
                    OptionKind::Range => {
                        let (low, high) = option.range?;
                        Some(split_at_0(low, high))
                    }
                    OptionKind::Choice => {
                        let mut numbers: Vec<i64> = option.names.values().copied().collect();
                        numbers.sort_unstable();
                        numbers.dedup();
                        let values: Vec<_> = numbers
                            .into_iter()
                            .map(|n| Interval::exactly(n as f64))
                            .collect();
                        (!values.is_empty()).then_some(values)
                    }
                }
            }
        };
    }

    let n = match option {
        Some(option) => match option.number(val) {
            Some(n) => n,
            None if reads_as_rolled_default(val, option) => return default_values(option),
            None => return None,
        },
        None => yaml_value_as_i64(val)?,
    };
    Some(vec![Interval::exactly(n as f64)])
}

/// The whole numbers from `low` to `high`, with 0 on its own: dividing by it can't be worked
/// out, by the others can
fn split_at_0(low: i64, high: i64) -> Vec<Interval> {
    let (low, high) = (low.min(high), low.max(high));
    if low > 0 || high < 0 || low == high {
        return vec![Interval::of(low as f64, high as f64)];
    }
    let mut parts = Vec::with_capacity(3);
    if low < 0 {
        parts.push(Interval::of(low as f64, -1.0));
    }
    parts.push(Interval::exactly(0.0));
    if high > 0 {
        parts.push(Interval::of(1.0, high as f64));
    }
    parts
}

/// Whether a range reads the value as its default, when that's a roll. `number` reads it when
/// the default is a number.
fn reads_as_rolled_default(val: &Value, option: &OptionValues) -> bool {
    if option.kind != OptionKind::Range || !matches!(option.default, Some(OptionDefault::Random(_)))
    {
        return false;
    }
    let text = match val.as_bool() {
        Some(b) => b.to_string(),
        None => match val.as_str() {
            Some(text) => text.trim().to_lowercase(),
            None => return false,
        },
    };
    let true_ = matches!(text.as_str(), "true" | "yes" | "on");
    text == "default" || (true_ && option.range.is_some_and(|(low, _)| low == 0))
}

/// How many parts an expression has
fn expr_size(expr: &Expr) -> usize {
    1 + match expr {
        Expr::Number(_) | Expr::Option(_) => 0,
        Expr::Neg(e) => expr_size(e),
        Expr::Add(a, b) | Expr::Sub(a, b) | Expr::Mul(a, b) | Expr::Div(a, b) => {
            expr_size(a) + expr_size(b)
        }
        Expr::Min(args) | Expr::Max(args) => args.iter().map(expr_size).sum(),
    }
}

/// The options in an expression, once each
fn option_names<'a>(expr: &'a Expr, names: &mut Vec<&'a str>) {
    match expr {
        Expr::Number(_) => {}
        Expr::Option(name) => {
            if !names.contains(&name.as_str()) {
                names.push(name);
            }
        }
        Expr::Neg(e) => option_names(e, names),
        Expr::Add(a, b) | Expr::Sub(a, b) | Expr::Mul(a, b) | Expr::Div(a, b) => {
            option_names(a, names);
            option_names(b, names);
        }
        Expr::Min(args) | Expr::Max(args) => {
            for arg in args {
                option_names(arg, names);
            }
        }
    }
}

/// What an expression could be, with each option somewhere in what it stands for
fn evaluate_expr(expr: &Expr, values: &HashMap<&str, Interval>) -> Result<Interval, String> {
    let eval = |e: &Expr| evaluate_expr(e, values);
    Ok(match expr {
        Expr::Number(n) => Interval::exactly(*n),
        Expr::Option(name) => values[name.as_str()],
        Expr::Neg(e) => {
            let i = eval(e)?;
            Interval::of(-i.high, -i.low)
        }
        Expr::Add(a, b) => {
            let (a, b) = (eval(a)?, eval(b)?);
            Interval::of(a.low + b.low, a.high + b.high)
        }
        Expr::Sub(a, b) => {
            let (a, b) = (eval(a)?, eval(b)?);
            Interval::of(a.low - b.high, a.high - b.low)
        }
        Expr::Mul(a, b) => eval(a)?.corners(eval(b)?, |x, y| x * y),
        Expr::Div(a, b) => {
            let (a, b) = (eval(a)?, eval(b)?);
            if b.low <= 0.0 && b.high >= 0.0 {
                return Err("It could divide by 0".into());
            }
            a.corners(b, |x, y| x / y)
        }
        Expr::Min(args) | Expr::Max(args) => {
            let mut values = args.iter().map(eval);
            let mut result = values.next().expect("functions have an argument")?;
            for value in values {
                let value = value?;
                result = if matches!(expr, Expr::Min(_)) {
                    Interval::of(result.low.min(value.low), result.high.min(value.high))
                } else {
                    Interval::of(result.low.max(value.low), result.high.max(value.high))
                };
            }
            result
        }
    })
}

/// How far apart numbers can be and still be the same, for decimals that aren't exact:
/// `3 * 0.1 == 0.3`
fn tolerance(a: f64, b: f64) -> f64 {
    1e-12 * a.abs().max(b.abs()).max(1.0)
}

fn could_hold(left: Interval, comparison: Comparison, right: Interval) -> bool {
    match comparison {
        Comparison::Greater => left.high > right.low + tolerance(left.high, right.low),
        Comparison::GreaterOrEqual => left.high >= right.low - tolerance(left.high, right.low),
        Comparison::Less => left.low < right.high - tolerance(left.low, right.high),
        Comparison::LessOrEqual => left.low <= right.high + tolerance(left.low, right.high),
        Comparison::Equal => {
            left.low <= right.high + tolerance(left.low, right.high)
                && right.low <= left.high + tolerance(right.low, left.high)
        }
        Comparison::NotEqual => {
            let point = left.low == left.high && right.low == right.high;
            !(point && (left.low - right.low).abs() <= tolerance(left.low, right.low))
        }
    }
}

/// Whether the condition could hold for the game's section of a YAML. It doesn't when an
/// option in it has no number. An error says why it can't be told, when it could hold for no
/// value of the options and can't be worked out for some.
pub fn evaluate(
    condition: &Condition,
    game_yaml: &Value,
    options: Option<&GameOptions>,
) -> anyhow::Result<bool> {
    let mut names = Vec::new();
    option_names(&condition.left, &mut names);
    option_names(&condition.right, &mut names);
    let mut possible = Vec::with_capacity(names.len());
    for name in &names {
        match option_values(name, game_yaml, options) {
            Some(values) if !values.is_empty() => possible.push(values),
            _ => return Ok(false),
        }
    }

    for values in &mut possible {
        values.sort_by(|a, b| a.low.total_cmp(&b.low).then(a.high.total_cmp(&b.high)));
        values.dedup();
    }

    // Too much to try one by one: the options with the most values stand for every value from
    // their lowest to their highest, until it isn't
    let size = expr_size(&condition.left) + expr_size(&condition.right);
    let too_much = |possible: &[Vec<Interval>]| {
        possible
            .iter()
            .try_fold(1usize, |total, values| total.checked_mul(values.len()))
            .is_none_or(|total| total > MAX_COMBINATIONS || total.saturating_mul(size) > MAX_WORK)
    };
    while too_much(&possible) {
        let most = possible
            .iter_mut()
            .max_by_key(|values| values.len())
            .expect("there are options when there's too much");
        // Every option is one span: nothing's left to merge
        if most.len() == 1 {
            break;
        }
        let all = most
            .iter()
            .copied()
            .reduce(Interval::union)
            .expect("options have a value");
        *most = vec![all];
    }

    // Every combination of the options' values, like counting with a digit for each option
    let mut choice = vec![0; names.len()];
    let mut error = None;
    loop {
        let values: HashMap<&str, Interval> = names
            .iter()
            .zip(&possible)
            .zip(&choice)
            .map(|((name, values), &i)| (*name, values[i]))
            .collect();
        let sides = evaluate_expr(&condition.left, &values)
            .and_then(|left| Ok((left, evaluate_expr(&condition.right, &values)?)));
        match sides {
            Ok((left, right)) => {
                if could_hold(left, condition.comparison, right) {
                    return Ok(true);
                }
            }
            Err(e) => error = Some(e),
        }

        let mut digit = 0;
        loop {
            if digit == choice.len() {
                return match error {
                    Some(e) => Err(anyhow::anyhow!(e)),
                    None => Ok(false),
                };
            }
            choice[digit] += 1;
            if choice[digit] < possible[digit].len() {
                break;
            }
            choice[digit] = 0;
            digit += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saphyr::LoadableYamlNode;
    use std::collections::HashMap;

    fn yaml(raw: &str) -> Value {
        Value::load_from_str(raw)
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
    }

    fn range(default: i64, low: i64, high: i64) -> OptionValues {
        OptionValues {
            kind: OptionKind::Range,
            names: HashMap::new(),
            range: Some((low, high)),
            default: Some(OptionDefault::Number(default)),
        }
    }

    fn hat_in_time() -> GameOptions {
        GameOptions::from([
            ("BadgeSellerMinItems".to_string(), range(4, 0, 10)),
            ("BadgeSellerMaxItems".to_string(), range(8, 0, 10)),
            ("MinPonCost".to_string(), range(75, 10, 800)),
            ("MaxPonCost".to_string(), range(300, 10, 800)),
        ])
    }

    const BADGE_SELLER: &str =
        "(BadgeSellerMinItems + BadgeSellerMaxItems) / 2 * (MinPonCost + MaxPonCost) / 2 > 1125";

    fn holds(expression: &str, raw: &str, options: Option<&GameOptions>) -> bool {
        evaluate(&parse(expression).unwrap(), &yaml(raw), options).unwrap()
    }

    #[test]
    fn test_badge_seller_cost() {
        let options = hat_in_time();
        // The defaults: 6 * 187.5 = 1125, which isn't more
        assert!(!holds(BADGE_SELLER, "{}", Some(&options)));
        // (4 + 10) / 2 * (400 + 300) / 2 = 2450, the others at their defaults
        assert!(holds(
            BADGE_SELLER,
            "BadgeSellerMaxItems: 10\nMinPonCost: 400\n",
            Some(&options)
        ));
        // Min and max the wrong way around average the same
        assert!(holds(
            BADGE_SELLER,
            "BadgeSellerMinItems: 10\nBadgeSellerMaxItems: 4\nMinPonCost: 400\n",
            Some(&options)
        ));
        // Without defaults, the options it doesn't set have no number
        assert!(!holds(
            BADGE_SELLER,
            "BadgeSellerMaxItems: 10\nMinPonCost: 400\n",
            None
        ));
    }

    #[test]
    fn test_rolls_compare_by_what_they_could_be() {
        let options = hat_in_time();
        // Could roll 800
        assert!(holds(
            "MinPonCost > 700",
            "MinPonCost: random",
            Some(&options)
        ));
        assert!(!holds(
            "MinPonCost > 800",
            "MinPonCost: random",
            Some(&options)
        ));
        assert!(holds(
            "MinPonCost > 400",
            "MinPonCost: random-range-300-500",
            Some(&options)
        ));
        assert!(holds(
            "MinPonCost > 400",
            "MinPonCost:\n  100: 1\n  500: 1\n",
            Some(&options)
        ));
        assert!(!holds(
            "MinPonCost > 400",
            "MinPonCost:\n  100: 1\n  500: 0\n",
            Some(&options)
        ));
    }

    #[test]
    fn test_named_values_and_functions() {
        let options = GameOptions::from([(
            "goal_amount".to_string(),
            OptionValues {
                kind: OptionKind::Range,
                names: HashMap::from([("all".to_string(), 100)]),
                range: Some((1, 100)),
                default: Some(OptionDefault::Number(50)),
            },
        )]);
        assert!(holds(
            "goal_amount >= 100",
            "goal_amount: all",
            Some(&options)
        ));
        assert!(holds(
            "min(goal_amount, 10) == 10",
            "goal_amount: all",
            Some(&options)
        ));
        assert!(holds("max(goal_amount, 10) == 50", "{}", Some(&options)));
        assert!(holds("-goal_amount < 0", "{}", Some(&options)));
        assert!(holds("goal_amount * 1.5 == 75", "{}", Some(&options)));
        // Text isn't a number
        assert!(!holds(
            "goal_amount > 0",
            "goal_amount: lots",
            Some(&options)
        ));
    }

    #[test]
    fn test_rolled_defaults() {
        let options = GameOptions::from([
            (
                "farm".to_string(),
                OptionValues {
                    kind: OptionKind::Choice,
                    names: HashMap::from([("standard".to_string(), 0), ("beach".to_string(), 6)]),
                    range: None,
                    default: Some(OptionDefault::Random("random".into())),
                },
            ),
            (
                "seed".to_string(),
                OptionValues {
                    kind: OptionKind::Range,
                    names: HashMap::new(),
                    range: Some((0, 100)),
                    default: Some(OptionDefault::Random("random".into())),
                },
            ),
        ]);
        // Not set, it's rolled
        assert!(holds("farm > 0", "{}", Some(&options)));
        assert!(!holds("farm > 6", "{}", Some(&options)));
        assert!(holds("seed > 90", "{}", Some(&options)));
        // A range reads `default` and `true` as its default
        assert!(holds("seed > 90", "seed: default", Some(&options)));
        assert!(holds("seed > 90", "seed: true", Some(&options)));
    }

    #[test]
    fn test_default_and_true_on_ranges() {
        let options = hat_in_time();
        assert!(holds(
            "MinPonCost == 75",
            "MinPonCost: default",
            Some(&options)
        ));
        assert!(holds(
            "MinPonCost == 75",
            "MinPonCost:\n  default: 1\n  500: 1\n",
            Some(&options)
        ));
        // From 0 with a default that isn't, `true` is the default and `false` is 0
        assert!(holds(
            "BadgeSellerMaxItems == 8",
            "BadgeSellerMaxItems: true",
            Some(&options)
        ));
        assert!(holds(
            "BadgeSellerMaxItems == 0",
            "BadgeSellerMaxItems: false",
            Some(&options)
        ));
        // A range from 10 doesn't read them
        assert!(!holds("MinPonCost > 0", "MinPonCost: true", Some(&options)));
    }

    #[test]
    fn test_values_that_could_be_rolled_are_tried_one_by_one() {
        let options = hat_in_time();
        // 1 or 5, never 3
        assert!(!holds(
            "MinPonCost == 3",
            "MinPonCost:\n  1: 1\n  5: 1\n",
            Some(&options)
        ));
        assert!(holds(
            "MinPonCost == 5",
            "MinPonCost:\n  1: 1\n  5: 1\n",
            Some(&options)
        ));
        // The same roll everywhere the option is
        assert!(!holds(
            "MinPonCost - MinPonCost != 0",
            "MinPonCost:\n  1: 1\n  5: 1\n",
            Some(&options)
        ));
        // A value without a number is one it could roll, which isn't more than 5
        assert!(holds(
            "MinPonCost > 5",
            "MinPonCost:\n  lots: 1\n  7: 1\n",
            Some(&options)
        ));
        assert!(!holds(
            "MinPonCost > 5",
            "MinPonCost:\n  lots: 1\n",
            Some(&options)
        ));
        // A choice rolled at random is one of its values
        let choice = GameOptions::from([(
            "c".to_string(),
            OptionValues {
                kind: OptionKind::Choice,
                names: HashMap::from([("a".to_string(), 0), ("b".to_string(), 5)]),
                range: None,
                default: None,
            },
        )]);
        assert!(!holds("c == 3", "c: random", Some(&choice)));
        assert!(holds("c == 5", "c: random", Some(&choice)));
    }

    #[test]
    fn test_options_with_the_most_values_are_merged_first() {
        let mut options: GameOptions = (0..10)
            .map(|i| (format!("r{i}"), range(0, 0, 10)))
            .collect();
        options.insert(
            "c".to_string(),
            OptionValues {
                kind: OptionKind::Choice,
                names: HashMap::from([("a".to_string(), 0), ("b".to_string(), 2)]),
                range: None,
                default: None,
            },
        );
        let mut raw = "c:\n  a: 1\n  b: 1\n".to_string();
        raw.extend((0..10).map(|i| format!("r{i}:\n  random: 1\n  random-high: 1\n")));
        let rolled: String = (0..10).map(|i| format!(" + r{i} * 0")).collect();
        // `c` is 0 or 2, never 1
        assert!(!holds(&format!("c{rolled} == 1"), &raw, Some(&options)));
        assert!(holds(&format!("c{rolled} == 2"), &raw, Some(&options)));
    }

    #[test]
    fn test_too_many_combinations_stand_for_every_value_between() {
        let options: GameOptions = (0..13)
            .map(|i| (format!("o{i}"), range(0, 0, 10)))
            .collect();
        let raw: String = (0..13)
            .map(|i| format!("o{i}:\n  1: 1\n  5: 1\n"))
            .collect();
        let sum = (0..13)
            .map(|i| format!("o{i}"))
            .collect::<Vec<_>>()
            .join(" + ");
        // 2^13 combinations, past the limit: the sum is anything from 13 to 65
        assert!(holds(&format!("{sum} == 14"), &raw, Some(&options)));
        assert!(!holds(&format!("{sum} > 65"), &raw, Some(&options)));
    }

    #[test]
    fn test_decimals_compare_as_written() {
        assert!(holds("3 * 0.1 == 0.3", "{}", None));
        assert!(!holds("3 * 0.1 != 0.3", "{}", None));
        assert!(!holds("3 * 0.1 > 0.3", "{}", None));
        assert!(holds("3 * 0.1 >= 0.3", "{}", None));
        assert!(holds("0.3 <= 3 * 0.1", "{}", None));
        assert!(!holds("0.3 < 3 * 0.1", "{}", None));
        // Whole numbers are told apart however big
        assert!(holds("1000000001 > 1000000000", "{}", None));
        assert!(holds("100000000001 != 100000000000", "{}", None));
        assert!(!holds("100000000001 == 100000000000", "{}", None));
    }

    #[test]
    fn test_division_by_a_roll_that_could_be_0() {
        let options = hat_in_time();
        // 0 can't be divided by, 1 to 10 can, and some of them make it hold
        let condition = parse("MaxPonCost / BadgeSellerMinItems > 100").unwrap();
        assert!(
            evaluate(
                &condition,
                &yaml("BadgeSellerMinItems: random"),
                Some(&options)
            )
            .unwrap()
        );
        // None of 1 to 10 do, so whether it would for 0 can't be told
        let condition = parse("MaxPonCost / BadgeSellerMinItems > 1000").unwrap();
        assert!(
            evaluate(
                &condition,
                &yaml("BadgeSellerMinItems: random"),
                Some(&options)
            )
            .is_err()
        );
        assert_eq!(split_at_0(-3, 3).len(), 3);
        assert_eq!(split_at_0(1, 3), vec![Interval::of(1.0, 3.0)]);
        assert_eq!(split_at_0(0, 0), vec![Interval::exactly(0.0)]);
    }

    #[test]
    fn test_division_by_what_could_be_0_is_an_error() {
        let options = hat_in_time();
        let condition = parse("MaxPonCost / BadgeSellerMinItems > 10").unwrap();
        assert!(evaluate(&condition, &yaml("BadgeSellerMinItems: 0"), Some(&options)).is_err());
        assert!(evaluate(&condition, &yaml("BadgeSellerMinItems: 2"), Some(&options)).unwrap());
    }

    #[test]
    fn test_parse_errors() {
        for (text, error) in [
            ("", "empty"),
            ("a + b", "needs a comparison"),
            ("a = 1", "\"==\""),
            ("a > 1 > 2", "compares once"),
            ("(a > 1", "Expected"),
            ("avg(a, b) > 1", "no function"),
            ("a > 1 b", "Unexpected"),
            ("1.2.3 > 1", "isn't a number"),
            ("a $ b > 1", "Unexpected"),
            ("a > ", "ends too early"),
        ] {
            let parsed = parse(text);
            assert!(
                parsed.as_ref().is_err_and(|e| e.contains(error)),
                "{text}: {parsed:?}"
            );
        }
        let deep = format!("{}a{} > 1", "(".repeat(100), ")".repeat(100));
        assert!(parse(&deep).unwrap_err().contains("too deep"));
        assert!(parse(&"a+".repeat(600)).unwrap_err().contains("longer"));
    }

    #[test]
    fn test_comparisons() {
        for (text, holds_) in [
            ("2 > 1", true),
            ("1 > 1", false),
            ("1 >= 1", true),
            ("1 < 2", true),
            ("2 <= 1", false),
            ("1 == 1", true),
            ("1 != 1", false),
            ("1 != 2", true),
            ("1 + 2 * 3 == 7", true),
            ("(1 + 2) * 3 == 9", true),
            ("10 - 2 - 3 == 5", true),
            ("8 / 2 / 2 == 2", true),
        ] {
            assert_eq!(holds(text, "{}", None), holds_, "{text}");
        }
    }
}
