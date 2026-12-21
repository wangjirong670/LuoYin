use serde::{Deserialize, Serialize};

const MAX_EXPR_LEN: usize = 4096;
const MAX_DEPTH: usize = 64;

/// Structured outcome of deterministic arithmetic evaluation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalcEvalResult {
    pub expression: String,
    pub value: f64,
    pub formatted: String,
}

/// Deterministic recursive-descent arithmetic evaluator.
///
/// Supports `+`, `-`, `*`, `/`, `^`/`**`, unary `+/-`, parentheses,
/// `round(x[, digits])`, `min(a, ...)`, `max(a, ...)`, `abs(x)`,
/// `sqrt(x)`, `ln(x)`, `log10(x)`, `exp(x)`, `floor(x)`, and `ceil(x)`.
pub fn evaluate_calc_expression(
    expression: &str,
    precision: Option<usize>,
) -> Result<CalcEvalResult, String> {
    let trimmed = expression.trim();
    if trimmed.is_empty() {
        return Err("算术表达式不能为空".into());
    }
    if trimmed.len() > MAX_EXPR_LEN {
        return Err(format!(
            "算术表达式长度超过上限（{} > {MAX_EXPR_LEN} 字节）",
            trimmed.len()
        ));
    }
    if let Some(p) = precision
        && p > 12
    {
        return Err(format!("precision={p} 超出允许范围（0..=12）"));
    }

    let tokens = tokenize(trimmed)?;
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        depth: 0,
    };
    let raw_val = parser.parse_expr()?;
    if parser.pos != parser.tokens.len() {
        return Err(format!(
            "表达式存在未解析的尾部符号（位置 {}）",
            parser.pos
        ));
    }
    if !raw_val.is_finite() {
        return Err("计算结果溢出或为非有限数值（NaN/Inf）".into());
    }

    let value = match precision {
        Some(p) => {
            let factor = 10f64.powi(p as i32);
            let rounded = (raw_val * factor).round() / factor;
            if rounded == 0.0 { 0.0 } else { rounded }
        }
        None => {
            if raw_val == 0.0 { 0.0 } else { raw_val }
        }
    };

    let formatted = match precision {
        Some(p) => format!("{value:.p$}"),
        None => format_clean_float(value),
    };

    Ok(CalcEvalResult {
        expression: trimmed.to_string(),
        value,
        formatted,
    })
}

fn format_clean_float(v: f64) -> String {
    if (v - v.round()).abs() < 1e-12 && v.abs() < 1e15 {
        format!("{:.1}", v.round())
    } else {
        let s = format!("{v:.10}");
        let s = s.trim_end_matches('0').trim_end_matches('.');
        if s.contains('.') {
            s.to_string()
        } else {
            format!("{s}.0")
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Number(f64),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Caret,
    LParen,
    RParen,
    Comma,
}

fn tokenize(input: &str) -> Result<Vec<Token>, String> {
    let bytes = input.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'+' => {
                tokens.push(Token::Plus);
                i += 1;
            }
            b'-' => {
                tokens.push(Token::Minus);
                i += 1;
            }
            b'*' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    tokens.push(Token::Caret);
                    i += 2;
                } else {
                    tokens.push(Token::Star);
                    i += 1;
                }
            }
            b'/' => {
                tokens.push(Token::Slash);
                i += 1;
            }
            b'^' => {
                tokens.push(Token::Caret);
                i += 1;
            }
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            b'0'..=b'9' | b'.' => {
                let start = i;
                let mut seen_dot = false;
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                    if bytes[i] == b'.' {
                        if seen_dot {
                            return Err(format!("非法数字格式（位置 {i}）"));
                        }
                        seen_dot = true;
                    }
                    i += 1;
                }
                if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
                    i += 1;
                    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                        i += 1;
                    }
                    let exp_start = i;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i == exp_start {
                        return Err(format!("科学计数法缺少指数（位置 {exp_start}）"));
                    }
                }
                let raw = &input[start..i];
                let num: f64 = raw
                    .parse()
                    .map_err(|_| format!("无法解析数值 '{raw}'"))?;
                if !num.is_finite() {
                    return Err(format!("数值 '{raw}' 超出有限范围"));
                }
                tokens.push(Token::Number(num));
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let ident = input[start..i].to_ascii_lowercase();
                tokens.push(Token::Ident(ident));
            }
            _ => {
                let ch = input[i..].chars().next().unwrap_or('?');
                return Err(format!("表达式包含不支持的字符 '{ch}'（位置 {i}）"));
            }
        }
    }

    if tokens.is_empty() {
        return Err("算术表达式不能为空".into());
    }
    Ok(tokens)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos).cloned();
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(format!("表达式嵌套深度超过上限（{MAX_DEPTH}）"));
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn parse_expr(&mut self) -> Result<f64, String> {
        self.enter()?;
        let mut lhs = self.parse_term()?;
        while let Some(tok) = self.peek() {
            match tok {
                Token::Plus => {
                    self.next();
                    let rhs = self.parse_term()?;
                    lhs += rhs;
                }
                Token::Minus => {
                    self.next();
                    let rhs = self.parse_term()?;
                    lhs -= rhs;
                }
                _ => break,
            }
            if !lhs.is_finite() {
                self.leave();
                return Err("算术运算结果溢出".into());
            }
        }
        self.leave();
        Ok(lhs)
    }

    fn parse_term(&mut self) -> Result<f64, String> {
        self.enter()?;
        let mut lhs = self.parse_power()?;
        while let Some(tok) = self.peek() {
            match tok {
                Token::Star => {
                    self.next();
                    let rhs = self.parse_power()?;
                    lhs *= rhs;
                }
                Token::Slash => {
                    self.next();
                    let rhs = self.parse_power()?;
                    if rhs == 0.0 {
                        self.leave();
                        return Err("除数不能为 0".into());
                    }
                    lhs /= rhs;
                }
                _ => break,
            }
            if !lhs.is_finite() {
                self.leave();
                return Err("算术运算结果溢出".into());
            }
        }
        self.leave();
        Ok(lhs)
    }

    fn parse_power(&mut self) -> Result<f64, String> {
        self.enter()?;
        let base = self.parse_unary()?;
        let val = if matches!(self.peek(), Some(Token::Caret)) {
            self.next();
            let exp = self.parse_power()?;
            let res = base.powf(exp);
            if !res.is_finite() {
                self.leave();
                return Err("幂运算结果非法或溢出".into());
            }
            res
        } else {
            base
        };
        self.leave();
        Ok(val)
    }

    fn parse_unary(&mut self) -> Result<f64, String> {
        self.enter()?;
        let res = match self.peek() {
            Some(Token::Plus) => {
                self.next();
                self.parse_unary()?
            }
            Some(Token::Minus) => {
                self.next();
                -self.parse_unary()?
            }
            _ => self.parse_primary()?,
        };
        self.leave();
        Ok(res)
    }

    fn parse_primary(&mut self) -> Result<f64, String> {
        match self.next() {
            Some(Token::Number(n)) => Ok(n),
            Some(Token::LParen) => {
                let inner = self.parse_expr()?;
                match self.next() {
                    Some(Token::RParen) => Ok(inner),
                    _ => Err("缺少匹配的右括号 ')'".into()),
                }
            }
            Some(Token::Ident(name)) => {
                if !matches!(self.peek(), Some(Token::LParen)) {
                    return Err(format!("未知标识符 '{name}'（仅支持显式函数调用）"));
                }
                self.next();
                let mut args = Vec::new();
                if !matches!(self.peek(), Some(Token::RParen)) {
                    loop {
                        args.push(self.parse_expr()?);
                        match self.peek() {
                            Some(Token::Comma) => {
                                self.next();
                            }
                            Some(Token::RParen) => break,
                            _ => return Err(format!("函数 '{name}' 参数列表语法错误")),
                        }
                    }
                }
                self.next();
                eval_builtin_fn(&name, &args)
            }
            Some(other) => Err(format!("意外的语法符号：{other:?}")),
            None => Err("表达式意外结束".into()),
        }
    }
}

fn eval_builtin_fn(name: &str, args: &[f64]) -> Result<f64, String> {
    match name {
        "abs" => {
            if args.len() != 1 {
                return Err("abs(x) 仅接受 1 个参数".into());
            }
            Ok(args[0].abs())
        }
        "min" => {
            if args.is_empty() {
                return Err("min(...) 至少需要 1 个参数".into());
            }
            Ok(args.iter().copied().fold(f64::INFINITY, f64::min))
        }
        "max" => {
            if args.is_empty() {
                return Err("max(...) 至少需要 1 个参数".into());
            }
            Ok(args.iter().copied().fold(f64::NEG_INFINITY, f64::max))
        }
        "round" => match args.len() {
            1 => Ok(args[0].round()),
            2 => {
                let d = args[1];
                if !d.is_finite() || !(0.0..=12.0).contains(&d) || (d - d.round()).abs() > 1e-9 {
                    return Err("round(x, digits) 的 digits 必须为 0..=12 的整数".into());
                }
                let factor = 10f64.powi(d.round() as i32);
                let out = (args[0] * factor).round() / factor;
                if !out.is_finite() {
                    return Err("round 结果溢出".into());
                }
                Ok(out)
            }
            _ => Err("round 仅接受 1 或 2 个参数".into()),
        },
        "sqrt" => {
            if args.len() != 1 {
                return Err("sqrt(x) 仅接受 1 个参数".into());
            }
            let x = args[0];
            if x < 0.0 {
                return Err("sqrt(x) 定义域错误：参数不能为负数".into());
            }
            let out = x.sqrt();
            if !out.is_finite() {
                return Err("sqrt 结果溢出或为非有限数值".into());
            }
            Ok(out)
        }
        "ln" => {
            if args.len() != 1 {
                return Err("ln(x) 仅接受 1 个参数".into());
            }
            let x = args[0];
            if x <= 0.0 {
                return Err("ln(x) 定义域错误：参数必须大于 0".into());
            }
            let out = x.ln();
            if !out.is_finite() {
                return Err("ln 结果溢出或为非有限数值".into());
            }
            Ok(out)
        }
        "log10" => {
            if args.len() != 1 {
                return Err("log10(x) 仅接受 1 个参数".into());
            }
            let x = args[0];
            if x <= 0.0 {
                return Err("log10(x) 定义域错误：参数必须大于 0".into());
            }
            let out = x.log10();
            if !out.is_finite() {
                return Err("log10 结果溢出或为非有限数值".into());
            }
            Ok(out)
        }
        "exp" => {
            if args.len() != 1 {
                return Err("exp(x) 仅接受 1 个参数".into());
            }
            let out = args[0].exp();
            if !out.is_finite() {
                return Err("exp 结果溢出".into());
            }
            Ok(out)
        }
        "floor" => {
            if args.len() != 1 {
                return Err("floor(x) 仅接受 1 个参数".into());
            }
            let out = args[0].floor();
            if !out.is_finite() {
                return Err("floor 结果溢出或为非有限数值".into());
            }
            Ok(out)
        }
        "ceil" => {
            if args.len() != 1 {
                return Err("ceil(x) 仅接受 1 个参数".into());
            }
            let out = args[0].ceil();
            if !out.is_finite() {
                return Err("ceil 结果溢出或为非有限数值".into());
            }
            Ok(out)
        }
        other => Err(format!(
            "不支持的函数 '{other}'（支持 abs, min, max, round, sqrt, ln, log10, exp, floor, ceil）"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_precedence_power_and_builtins() {
        let a = evaluate_calc_expression("2 + 3 * 4 ^ 2", None).unwrap();
        assert!((a.value - 50.0).abs() < 1e-12);
        assert_eq!(a.formatted, "50.0");

        let b = evaluate_calc_expression("2 ** 3 ** 2", None).unwrap();
        assert!((b.value - 512.0).abs() < 1e-12);

        let c = evaluate_calc_expression("round(sqrt(2), 4)", Some(4)).unwrap();
        assert_eq!(c.formatted, "1.4142");

        let d = evaluate_calc_expression("max(abs(-7), min(10, 8), floor(6.9), ceil(5.1))", None)
            .unwrap();
        assert!((d.value - 8.0).abs() < 1e-12);
    }

    #[test]
    fn rejects_invalid_math_and_domain_errors() {
        assert!(evaluate_calc_expression("1 / 0", None).is_err());
        assert!(evaluate_calc_expression("sqrt(-1)", None).is_err());
        assert!(evaluate_calc_expression("ln(0)", None).is_err());
        assert!(evaluate_calc_expression("unknown(1)", None).is_err());
        assert!(evaluate_calc_expression("", None).is_err());
    }
}
