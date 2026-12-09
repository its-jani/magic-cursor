/// A local action the overlay can offer without calling an LLM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalAction {
    /// Open a detected URL in the default browser.
    OpenLink { url: String },
    /// Pretty-print JSON or normalize indentation, then copy.
    FormatAndCopy { formatted: String },
    /// Convert tabular text to CSV, then copy.
    CopyAsCsv { csv: String },
    /// Evaluate/copy a numeric sum or expression result.
    CopySumOrResult { result: String },
}

impl LocalAction {
    /// Short label shown on the button.
    pub fn label(&self) -> &'static str {
        match self {
            Self::OpenLink { .. } => "🌐 Open Link",
            Self::FormatAndCopy { .. } => "✨ Format & Copy",
            Self::CopyAsCsv { .. } => "📊 Copy as CSV",
            Self::CopySumOrResult { .. } => "🧮 Copy Sum / Result",
        }
    }
}

/// Detects structured patterns in `text` and returns zero-LLM actions.
pub fn detect_actions(text: &str) -> Vec<LocalAction> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut actions = Vec::new();

    if let Some(url) = detect_url(trimmed) {
        actions.push(LocalAction::OpenLink { url });
    }
    if let Some(formatted) = detect_json_or_code(trimmed) {
        actions.push(LocalAction::FormatAndCopy { formatted });
    }
    if let Some(csv) = detect_table_as_csv(trimmed) {
        actions.push(LocalAction::CopyAsCsv { csv });
    }
    if let Some(result) = detect_numbers_or_expression(trimmed) {
        actions.push(LocalAction::CopySumOrResult { result });
    }

    actions
}

fn detect_url(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| "\"'()<>[]{},".contains(c));
        let lower = cleaned.to_lowercase();
        if (lower.starts_with("http://") || lower.starts_with("https://")) && cleaned.len() > 10 {
            return Some(cleaned.to_string());
        }
    }
    // Also detect bare www.
    for token in text.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| "\"'()<>[]{},".contains(c));
        let lower = cleaned.to_lowercase();
        if lower.starts_with("www.") && cleaned.contains('.') {
            return Some(format!("https://{cleaned}"));
        }
    }
    None
}

fn detect_json_or_code(text: &str) -> Option<String> {
    // JSON pretty print
    if (text.starts_with('{') && text.ends_with('}'))
        || (text.starts_with('[') && text.ends_with(']'))
    {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
            if let Ok(pretty) = serde_json::to_string_pretty(&value) {
                if pretty != text {
                    return Some(pretty);
                }
                // Already formatted but still useful to copy normalized form
                return Some(pretty);
            }
        }
    }

    // Simple indentation normalization for code-like multi-line text
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() >= 2 {
        let codey = lines.iter().any(|l| {
            let t = l.trim_start();
            t.starts_with("fn ")
                || t.starts_with("def ")
                || t.starts_with("function ")
                || t.starts_with("class ")
                || t.starts_with("import ")
                || t.starts_with("const ")
                || t.starts_with("let ")
                || t.starts_with("var ")
                || t.starts_with('#')
                || t.contains("=>")
                || t.contains('{')
                || t.contains("};")
        });
        if codey {
            let min_indent = lines
                .iter()
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.chars().take_while(|c| *c == ' ' || *c == '\t').count())
                .min()
                .unwrap_or(0);
            let normalized = lines
                .iter()
                .map(|l| {
                    if l.trim().is_empty() {
                        String::new()
                    } else {
                        l.chars().skip(min_indent).collect::<String>()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            if normalized != text {
                return Some(normalized);
            }
        }
    }
    None
}

fn detect_table_as_csv(text: &str) -> Option<String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 2 {
        return None;
    }

    // Try tab-delimited
    let tab_counts: Vec<usize> = lines.iter().map(|l| l.matches('\t').count()).collect();
    if tab_counts.iter().all(|&c| c >= 1) && tab_counts.windows(2).all(|w| w[0] == w[1]) {
        let csv = lines
            .iter()
            .map(|l| l.split('\t').map(csv_escape).collect::<Vec<_>>().join(","))
            .collect::<Vec<_>>()
            .join("\n");
        return Some(csv);
    }

    // Try multi-space / pipe-delimited
    let pipe_counts: Vec<usize> = lines.iter().map(|l| l.matches('|').count()).collect();
    if pipe_counts.iter().all(|&c| c >= 2) && pipe_counts.windows(2).all(|w| w[0] == w[1]) {
        let csv = lines
            .iter()
            .map(|l| {
                l.trim_matches('|')
                    .split('|')
                    .map(|cell| csv_escape(cell.trim()))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Some(csv);
    }

    // Multi-column by runs of 2+ spaces
    let split_counts: Vec<usize> = lines.iter().map(|l| split_columns(l).len()).collect();
    if split_counts.iter().all(|&c| c >= 2) && split_counts.windows(2).all(|w| w[0] == w[1]) {
        let csv = lines
            .iter()
            .map(|l| {
                split_columns(l)
                    .into_iter()
                    .map(|cell| csv_escape(&cell))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Some(csv);
    }

    None
}

fn split_columns(line: &str) -> Vec<String> {
    let mut cols = Vec::new();
    let mut current = String::new();
    let mut space_run = 0usize;
    for ch in line.chars() {
        if ch == ' ' {
            space_run += 1;
        } else {
            if space_run >= 2 && !current.is_empty() {
                cols.push(current.trim().to_string());
                current.clear();
            } else if space_run > 0 && !current.is_empty() {
                current.push(' ');
            }
            space_run = 0;
            current.push(ch);
        }
    }
    if !current.trim().is_empty() {
        cols.push(current.trim().to_string());
    }
    cols
}

fn csv_escape(cell: &str) -> String {
    if cell.contains(',') || cell.contains('"') || cell.contains('\n') {
        format!("\"{}\"", cell.replace('"', "\"\""))
    } else {
        cell.to_string()
    }
}

fn detect_numbers_or_expression(text: &str) -> Option<String> {
    // Simple arithmetic expression like "12 + 3 * 4" or "100/4"
    let expr_chars_ok = text
        .chars()
        .all(|c| c.is_ascii_digit() || "+-*/().,% ".contains(c));
    let has_op = text.chars().any(|c| "+*/".contains(c)) || text.contains(" - ");
    let has_digit = text.chars().any(|c| c.is_ascii_digit());
    if expr_chars_ok && has_op && has_digit && text.len() <= 200 {
        if let Some(value) = eval_simple_expr(text) {
            return Some(format_value(value));
        }
    }

    // List of numbers -> sum
    let numbers = extract_numbers(text);
    if numbers.len() >= 2 {
        let sum: f64 = numbers.iter().sum();
        return Some(format!("Sum: {}", format_value(sum)));
    }

    None
}

fn extract_numbers(text: &str) -> Vec<f64> {
    let mut nums = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() || ch == '.' || (ch == '-' && current.is_empty()) {
            current.push(ch);
        } else {
            if let Ok(n) = current.parse::<f64>() {
                nums.push(n);
            }
            current.clear();
        }
    }
    if let Ok(n) = current.parse::<f64>() {
        nums.push(n);
    }
    // Avoid treating a single version-like number as "sum"
    nums
}

fn format_value(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.4}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

/// Minimal safe evaluator for + - * / and parentheses over f64.
fn eval_simple_expr(expr: &str) -> Option<f64> {
    let cleaned: String = expr
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ',')
        .collect();
    let mut p = Parser::new(&cleaned);
    let value = p.parse_expr()?;
    if p.pos == p.bytes.len() {
        Some(value)
    } else {
        None
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn parse_expr(&mut self) -> Option<f64> {
        let mut value = self.parse_term()?;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] as char {
                '+' => {
                    self.pos += 1;
                    value += self.parse_term()?;
                }
                '-' => {
                    self.pos += 1;
                    value -= self.parse_term()?;
                }
                _ => break,
            }
        }
        Some(value)
    }

    fn parse_term(&mut self) -> Option<f64> {
        let mut value = self.parse_factor()?;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] as char {
                '*' => {
                    self.pos += 1;
                    value *= self.parse_factor()?;
                }
                '/' => {
                    self.pos += 1;
                    let denom = self.parse_factor()?;
                    if denom.abs() < f64::EPSILON {
                        return None;
                    }
                    value /= denom;
                }
                _ => break,
            }
        }
        Some(value)
    }

    fn parse_factor(&mut self) -> Option<f64> {
        if self.pos >= self.bytes.len() {
            return None;
        }
        if self.bytes[self.pos] as char == '(' {
            self.pos += 1;
            let value = self.parse_expr()?;
            if self.pos >= self.bytes.len() || self.bytes[self.pos] as char != ')' {
                return None;
            }
            self.pos += 1;
            return Some(value);
        }
        if self.bytes[self.pos] as char == '-' {
            self.pos += 1;
            return Some(-self.parse_factor()?);
        }
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let c = self.bytes[self.pos] as char;
            if c.is_ascii_digit() || c == '.' {
                self.pos += 1;
            } else {
                break;
            }
        }
        if start == self.pos {
            return None;
        }
        std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()?
            .parse()
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_url() {
        let actions = detect_actions("see https://example.com/docs for info");
        assert!(
            matches!(actions.first(), Some(LocalAction::OpenLink { url }) if url == "https://example.com/docs")
        );
    }

    #[test]
    fn formats_json() {
        let actions = detect_actions("{\"a\":1,\"b\":2}");
        assert!(actions.iter().any(|a| matches!(a, LocalAction::FormatAndCopy { formatted } if formatted.contains("\"a\": 1"))));
    }

    #[test]
    fn detects_tab_table_as_csv() {
        let actions = detect_actions("name\tage\nAlice\t30\nBob\t25");
        assert!(actions.iter().any(|a| matches!(a, LocalAction::CopyAsCsv { csv } if csv.contains("name,age") && csv.contains("Alice,30"))));
    }

    #[test]
    fn detects_sum() {
        let actions = detect_actions("10 20 30");
        assert!(actions
            .iter()
            .any(|a| matches!(a, LocalAction::CopySumOrResult { result } if result == "Sum: 60")));
    }

    #[test]
    fn detects_expression() {
        let actions = detect_actions("12 + 3 * 4");
        assert!(actions
            .iter()
            .any(|a| matches!(a, LocalAction::CopySumOrResult { result } if result == "24")));
    }
}
