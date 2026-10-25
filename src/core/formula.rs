//! Движок формул для окна «Таблица» — замена Excel на Rust.
//!
//! Живёт в lib, а не в окне: формулы — чистая логика без egui, её покрывают
//! юнит-тесты (это **первые тесты в проекте**: `cargo test --lib`), а позже
//! переиспользует `vanguard_ai`. Окно (`app/sheets.rs`) хранит только сырой
//! ввод ячейки и вызывает [`Sheet::value`].
//!
//! Осознанно маленький, но честный набор:
//! - арифметика `+ - * / ^`, скобки, сравнения `= <> < <= > >=`, конкатенация `&`;
//! - ссылки `A1` и диапазоны `A1:B5` (диапазон — только в аргументах функций);
//! - функции `SUM AVERAGE MIN MAX COUNT ABS ROUND IF`;
//! - ошибки в стиле Excel: `#DIV/0! #NAME? #VALUE! #SYNTAX!` и своя `#CYCLE!`
//!   — циклические ссылки ловятся полным спуском по явному стеку;
//! - разделитель аргументов и `,`, и `;` (русская локаль Excel пишет `;`).
//!
//! Чего сознательно нет: ссылок на другие листы, форматирований, дат/времени,
//! абсолютных ссылок `$A$1`, приращений `A:A`, пользовательских функций.
//!
//! Пересчёт ленивый: [`Sheet::value`] кэширует результат, любая правка через
//! [`Sheet::set`] сбрасывает кэш целиком. На размерах сетки окна (сотни
//! ячеек) это дешевле, чем инкрементально разъезжать по графу зависимостей.

use std::collections::HashMap;
use std::fmt;

/// Ошибка вычисления. [`fmt::Display`] отдаёт ровно тот текст, что показывает
/// ячейка (и что пишется в файл при экспорте значений).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalError {
    /// `#DIV/0!` — деление на ноль (в том числе `AVERAGE` пустого диапазона).
    Div0,
    /// `#NAME?` — неизвестная функция.
    Name,
    /// `#VALUE!` — ожидалось число, встретился нечитаемый текст.
    Value,
    /// `#CYCLE!` — циклическая ссылка (в Excel это «Проверьте циклические
    /// ссылки», у нас — отдельный код, чтобы причину было видно в ячейке).
    Cycle,
    /// `#SYNTAX!` — формулу не удалось разобрать (скобка, оператор, лексика).
    Syntax,
}

impl EvalError {
    pub fn as_str(self) -> &'static str {
        match self {
            EvalError::Div0 => "#DIV/0!",
            EvalError::Name => "#NAME?",
            EvalError::Value => "#VALUE!",
            EvalError::Cycle => "#CYCLE!",
            EvalError::Syntax => "#SYNTAX!",
        }
    }
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Значение ячейки после вычисления.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Num(f64),
    Text(String),
    Bool(bool),
    Err(EvalError),
}

impl Value {
    /// Ноль для пустой ячейки, число из числа, `TRUE/FALSE` из логического,
    /// разбор текста — только если он похож на число. Иначе `#VALUE!`.
    ///
    /// Пустая ячейка даёт `0.0`: `=A1+1` с пустым `A1` равно 1, как в Excel.
    fn as_num(&self) -> Result<f64, EvalError> {
        match self {
            Value::Num(x) => Ok(*x),
            Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
            Value::Err(e) => Err(*e),
            Value::Text(t) => {
                let t = t.trim();
                if t.is_empty() {
                    Ok(0.0)
                } else {
                    t.parse::<f64>()
                        .ok()
                        .filter(|n| n.is_finite())
                        .ok_or(EvalError::Value)
                }
            }
        }
    }

    /// Отображаемая форма: для конкатенации `&` и для экспорта в CSV.
    pub fn display(&self) -> String {
        match self {
            Value::Num(x) => fmt_num(*x),
            Value::Text(t) => t.clone(),
            Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
            Value::Err(e) => e.as_str().to_string(),
        }
    }

    pub fn is_err(&self) -> bool {
        matches!(self, Value::Err(_))
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display())
    }
}

/// Формат числа для ячейки: целое без хвоста `.0`, дробное — до шести знаков
/// без нулей на конце (`.300000` → `.3`). Шесть знаков — компромисс: живой
/// `0.1+0.2` не превращается в `0.30000000000000004`, а `ROUND` по честной
/// десятичной арифметике мы всё равно не эмулируем.
pub fn fmt_num(n: f64) -> String {
    if !n.is_finite() {
        return n.to_string();
    }
    if n.fract() == 0.0 && n.abs() < 1e15 {
        return format!("{}", n as i64);
    }
    let s = format!("{:.6}", n);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    s.to_string()
}

/// Что лежит в ячейке до вычисления — результат классификации сырого ввода.
#[derive(Debug, Clone, PartialEq)]
pub enum CellInput {
    Empty,
    Number(f64),
    Text(String),
    /// Формула; ведущая `=` уже снята.
    Formula(String),
}

/// Классификация сырого ввода: `=` в **первой** позиции = формула (как в
/// Excel, пробел перед `=` оставляет текстом), иначе число с учётом пробелов
/// по краям (`" 42"` — число, Excel тоже правое выравнивание), иначе текст.
pub fn classify(raw: &str) -> CellInput {
    if let Some(rest) = raw.strip_prefix('=') {
        return CellInput::Formula(rest.trim().to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return CellInput::Empty;
    }
    match trimmed.parse::<f64>() {
        Ok(n) if n.is_finite() => CellInput::Number(n),
        _ => CellInput::Text(raw.to_string()),
    }
}

/// Имя столбца по индексу: `0 → "A"`, `25 → "Z"`, `26 → "AA"`.
pub fn col_name(col: usize) -> String {
    let mut col = col;
    let mut out = Vec::new();
    loop {
        out.push(b'A' + (col % 26) as u8);
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_else(|_| String::from("?"))
}

/// Имя ячейки для строки формулы: `cell_name(1, 0) == "B1"` (столбцы с нуля,
/// строки на экране с единицы).
pub fn cell_name(col: usize, row: usize) -> String {
    format!("{}{}", col_name(col), row + 1)
}

/// Разбор `A1` → `(col, row)` с нуля. `None` — не ссылка: нет цифр, строка 0,
/// имя длиннее разумного (`LOG10` — формальная ссылка, но `AB12X` — нет).
fn parse_cell_ident(s: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i == bytes.len() {
        return None; // буквы без цифр — это функция или литерал
    }
    let row: usize = s[i..].parse().ok()?;
    if row == 0 {
        return None;
    }
    let mut col: usize = 0;
    for b in s[..i].bytes() {
        col = col * 26 + ((b.to_ascii_uppercase() - b'A') as usize + 1);
    }
    col -= 1;
    // Потолок осознанный: сетка окна — сотни столбцов, ссылка на «тысячи»
    // всё равно указывала бы в пустоту, а длинные имена ломают разбор.
    if col > 1023 || row > 65536 {
        return None;
    }
    Some((col, row - 1))
}

/// Разобранная формула.
#[derive(Debug, Clone, PartialEq)]
enum Node {
    Num(f64),
    Str(String),
    Bool(bool),
    /// (col, row), оба с нуля.
    Ref(usize, usize),
    /// Диапазон с нормализованными границами: (col0, row0, col1, row1).
    Range(usize, usize, usize, usize),
    Neg(Box<Node>),
    /// Арифметический оператор `+ - * / ^` и конкатенация `&`.
    Bin(char, Box<Node>, Box<Node>),
    Cmp(Cmp, Box<Node>, Box<Node>),
    Call(String, Vec<Node>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Cmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

// ───────────────────────────── лексер ─────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(f64),
    /// Имя: функция (`SUM`), литерал (`TRUE`) или потенциальная ссылка (`A1`).
    Ident(String),
    Str(String),
    Op(char),
    Cmp(Cmp),
}

fn lex(src: &str) -> Result<Vec<Tok>, EvalError> {
    let chars: Vec<(usize, char)> = src.char_indices().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let (_, c) = chars[i];
        match c {
            ' ' | '\t' | '\r' | '\n' => i += 1,
            '"' => {
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < chars.len() {
                    let (_, c2) = chars[i];
                    if c2 == '"' {
                        // `""` внутри строки — вписанная кавычка (правило Excel).
                        if i + 1 < chars.len() && chars[i + 1].1 == '"' {
                            s.push('"');
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        s.push(c2);
                        i += 1;
                    }
                }
                if !closed {
                    return Err(EvalError::Syntax);
                }
                out.push(Tok::Str(s));
            }
            '0'..='9' => {
                let start = i;
                let mut seen_dot = false;
                while i < chars.len() {
                    let (_, c2) = chars[i];
                    if c2.is_ascii_digit() {
                        i += 1;
                    } else if c2 == '.' && !seen_dot {
                        seen_dot = true;
                        i += 1;
                    } else if (c2 == 'e' || c2 == 'E')
                        && i + 1 < chars.len()
                        && (chars[i + 1].1.is_ascii_digit()
                            || ((chars[i + 1].1 == '+' || chars[i + 1].1 == '-')
                                && i + 2 < chars.len()
                                && chars[i + 2].1.is_ascii_digit()))
                    {
                        i += 1;
                        // Знак экспоненты глотаем здесь же: петля ниже
                        // пропускает только цифры и первую точку, `-` из
                        // `2.5E-1` оборвал бы число на `2.5E`.
                        if matches!(chars[i].1, '+' | '-') {
                            i += 1;
                        }
                    } else {
                        break;
                    }
                }
                let text: String = chars[start..i].iter().map(|p| p.1).collect();
                match text.parse::<f64>() {
                    Ok(n) if n.is_finite() => out.push(Tok::Num(n)),
                    _ => return Err(EvalError::Syntax),
                }
            }
            'A'..='Z' | 'a'..='z' | '_' => {
                let start = i;
                while i < chars.len()
                    && (chars[i].1.is_ascii_alphanumeric() || chars[i].1 == '_')
                {
                    i += 1;
                }
                let text: String = chars[start..i].iter().map(|p| p.1).collect();
                out.push(Tok::Ident(text));
            }
            '+' | '-' | '*' | '/' | '^' | '(' | ')' | ',' | ';' | ':' | '&' => {
                out.push(Tok::Op(c));
                i += 1;
            }
            '=' => {
                out.push(Tok::Cmp(Cmp::Eq));
                i += 1;
            }
            '<' => {
                if i + 1 < chars.len() && chars[i + 1].1 == '>' {
                    out.push(Tok::Cmp(Cmp::Ne));
                    i += 2;
                } else if i + 1 < chars.len() && chars[i + 1].1 == '=' {
                    out.push(Tok::Cmp(Cmp::Le));
                    i += 2;
                } else {
                    out.push(Tok::Cmp(Cmp::Lt));
                    i += 1;
                }
            }
            '>' => {
                if i + 1 < chars.len() && chars[i + 1].1 == '=' {
                    out.push(Tok::Cmp(Cmp::Ge));
                    i += 2;
                } else {
                    out.push(Tok::Cmp(Cmp::Gt));
                    i += 1;
                }
            }
            _ => return Err(EvalError::Syntax),
        }
    }
    Ok(out)
}

// ───────────────────────────── парсер ─────────────────────────────
//
// Грамматика (снизу вверх):
//   expression    := comparison
//   comparison    := concat (cmp concat)*          — правая ассоциативность
//   concat        := additive ('&' additive)*
//   additive      := multiplicative (('+'|'-') multiplicative)*
//   multiplicative:= unary (('*'|'/') unary)*
//   unary         := ('-'|'+') unary | power
//   power         := range ('^' unary)?            — как в Python: -2^2 = -4
//   range         := primary (':' primary)?         — только Ref с обеих сторон
//   primary       := число | строка | ( expression ) | имя [ '(' args ')' ]

struct Parser {
    t: Vec<Tok>,
    i: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.t.get(self.i)
    }

    fn eat_op(&mut self, c: char) -> bool {
        if matches!(self.peek(), Some(Tok::Op(op)) if *op == c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn expect_op(&mut self, c: char) -> Result<(), EvalError> {
        if self.eat_op(c) {
            Ok(())
        } else {
            Err(EvalError::Syntax)
        }
    }

    fn parse(mut self) -> Result<Node, EvalError> {
        let node = self.comparison()?;
        if self.i != self.t.len() {
            return Err(EvalError::Syntax);
        }
        Ok(node)
    }

    fn comparison(&mut self) -> Result<Node, EvalError> {
        let lhs = self.concat()?;
        // `c` копируем до любого изменения `self`: `peek()` держит заимствование
        // `self.t`, и инкремент индекса внутри того же match не скомпилируется.
        let cmp = match self.peek() {
            Some(Tok::Cmp(c)) => Some(*c),
            _ => None,
        };
        match cmp {
            Some(c) => {
                self.i += 1;
                let rhs = self.comparison()?;
                Ok(Node::Cmp(c, Box::new(lhs), Box::new(rhs)))
            }
            None => Ok(lhs),
        }
    }

    fn concat(&mut self) -> Result<Node, EvalError> {
        let mut lhs = self.additive()?;
        while self.eat_op('&') {
            let rhs = self.additive()?;
            lhs = Node::Bin('&', Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn additive(&mut self) -> Result<Node, EvalError> {
        let mut lhs = self.multiplicative()?;
        loop {
            let op = match self.peek() {
                Some(Tok::Op('+')) => '+',
                Some(Tok::Op('-')) => '-',
                _ => break,
            };
            self.i += 1;
            let rhs = self.multiplicative()?;
            lhs = Node::Bin(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn multiplicative(&mut self) -> Result<Node, EvalError> {
        let mut lhs = self.unary()?;
        loop {
            let op = match self.peek() {
                Some(Tok::Op('*')) => '*',
                Some(Tok::Op('/')) => '/',
                _ => break,
            };
            self.i += 1;
            let rhs = self.unary()?;
            lhs = Node::Bin(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn unary(&mut self) -> Result<Node, EvalError> {
        match self.peek() {
            Some(Tok::Op('-')) => {
                self.i += 1;
                Ok(Node::Neg(Box::new(self.unary()?)))
            }
            Some(Tok::Op('+')) => {
                self.i += 1;
                self.unary()
            }
            _ => self.power(),
        }
    }

    fn power(&mut self) -> Result<Node, EvalError> {
        let base = self.range()?;
        if self.eat_op('^') {
            let exp = self.unary()?;
            return Ok(Node::Bin('^', Box::new(base), Box::new(exp)));
        }
        Ok(base)
    }

    /// `A1:B2` — только когда обе стороны ссылки; иначе это синтаксическая
    /// ошибка (`A1:(B2)` и подобные мы не поддерживаем вовсе).
    fn range(&mut self) -> Result<Node, EvalError> {
        let lhs = self.primary()?;
        if !self.eat_op(':') {
            return Ok(lhs);
        }
        let rhs = self.primary()?;
        match (lhs, rhs) {
            (Node::Ref(c0, r0), Node::Ref(c1, r1)) => Ok(Node::Range(
                c0.min(c1),
                r0.min(r1),
                c0.max(c1),
                r0.max(r1),
            )),
            _ => Err(EvalError::Syntax),
        }
    }

    fn primary(&mut self) -> Result<Node, EvalError> {
        match self.t.get(self.i).cloned() {
            None => Err(EvalError::Syntax),
            Some(Tok::Num(x)) => {
                self.i += 1;
                Ok(Node::Num(x))
            }
            Some(Tok::Str(s)) => {
                self.i += 1;
                Ok(Node::Str(s))
            }
            Some(Tok::Op('(')) => {
                self.i += 1;
                let node = self.comparison()?;
                self.expect_op(')')?;
                Ok(node)
            }
            Some(Tok::Ident(name)) => {
                self.i += 1;
                if matches!(self.peek(), Some(Tok::Op('('))) {
                    self.i += 1;
                    let mut args = Vec::new();
                    if !self.eat_op(')') {
                        loop {
                            args.push(self.comparison()?);
                            if self.eat_op(',') || self.eat_op(';') {
                                if matches!(self.peek(), Some(Tok::Op(')'))) {
                                    // хвостовой разделитель: `SUM(A1,)` — ошибка
                                    return Err(EvalError::Syntax);
                                }
                                continue;
                            }
                            self.expect_op(')')?;
                            break;
                        }
                    }
                    return Ok(Node::Call(name, args));
                }
                if name.eq_ignore_ascii_case("true") {
                    return Ok(Node::Bool(true));
                }
                if name.eq_ignore_ascii_case("false") {
                    return Ok(Node::Bool(false));
                }
                match parse_cell_ident(&name) {
                    Some((col, row)) => Ok(Node::Ref(col, row)),
                    None => Err(EvalError::Name),
                }
            }
            Some(_) => Err(EvalError::Syntax),
        }
    }
}

/// Разбор тела формулы (без ведущей `=`).
fn parse(src: &str) -> Result<Node, EvalError> {
    let toks = lex(src)?;
    Parser { t: toks, i: 0 }.parse()
}

// ───────────────────────────── вычисление ─────────────────────────────

/// Потолок размера одного диапазона: шире — не пересчитываем, иначе
/// `=SUM(A1:ZZ5000)` по чужому файлу заморозит кадр рендера.
const MAX_RANGE_CELLS: usize = 200_000;

/// Вычисляет ячейку (лениво, с кэшем и стеком против циклов).
///
/// Найденное **в стеке** возвращается сразу и **не кэшируется**: это
/// промежуточный заход в уже считающуюся ячейку. Кэшируется только
/// завершённое значение — а если ячейка в цикле, его завершённое значение
/// и есть ошибка, которую все зависящие от неё покажут честно.
fn eval_cell(
    raw: &HashMap<(usize, usize), String>,
    cache: &mut HashMap<(usize, usize), Value>,
    row: usize,
    col: usize,
    stack: &mut Vec<(usize, usize)>,
) -> Value {
    let key = (row, col);
    if stack.contains(&key) {
        return Value::Err(EvalError::Cycle);
    }
    if let Some(v) = cache.get(&key) {
        return v.clone();
    }
    let input = raw
        .get(&key)
        .map(|s| classify(s))
        .unwrap_or(CellInput::Empty);
    let value = match input {
        CellInput::Empty => Value::Text(String::new()),
        CellInput::Number(n) => Value::Num(n),
        CellInput::Text(t) => Value::Text(t),
        CellInput::Formula(body) => match parse(&body) {
            Ok(node) => {
                stack.push(key);
                let v = eval_node(&node, raw, cache, stack);
                stack.pop();
                v
            }
            Err(e) => Value::Err(e),
        },
    };
    cache.insert(key, value.clone());
    value
}

fn eval_node(
    node: &Node,
    raw: &HashMap<(usize, usize), String>,
    cache: &mut HashMap<(usize, usize), Value>,
    stack: &mut Vec<(usize, usize)>,
) -> Value {
    match node {
        Node::Num(x) => Value::Num(*x),
        Node::Str(s) => Value::Text(s.clone()),
        Node::Bool(b) => Value::Bool(*b),
        Node::Ref(col, row) => eval_cell(raw, cache, *row, *col, stack),
        // Диапазон вне функции (старый Excel тоже так): значение верхней
        // левой ячейки. В агрегатах диапазон разворачивается отдельно.
        Node::Range(c0, r0, _, _) => eval_cell(raw, cache, *r0, *c0, stack),
        Node::Neg(inner) => match eval_node(inner, raw, cache, stack) {
            Value::Err(e) => Value::Err(e),
            v => match v.as_num() {
                Ok(x) => Value::Num(-x),
                Err(e) => Value::Err(e),
            },
        },
        Node::Bin(op, a, b) => {
            let va = eval_node(a, raw, cache, stack);
            if let Value::Err(e) = va {
                return Value::Err(e);
            }
            let vb = eval_node(b, raw, cache, stack);
            if let Value::Err(e) = vb {
                return Value::Err(e);
            }
            if *op == '&' {
                return Value::Text(format!("{}{}", va.display(), vb.display()));
            }
            let (x, y) = match (va.as_num(), vb.as_num()) {
                (Ok(x), Ok(y)) => (x, y),
                (Err(e), _) | (_, Err(e)) => return Value::Err(e),
            };
            match op {
                '+' => Value::Num(x + y),
                '-' => Value::Num(x - y),
                '*' => Value::Num(x * y),
                '/' => {
                    if y == 0.0 {
                        Value::Err(EvalError::Div0)
                    } else {
                        Value::Num(x / y)
                    }
                }
                '^' => Value::Num(x.powf(y)),
                _ => Value::Err(EvalError::Syntax),
            }
        }
        Node::Cmp(op, a, b) => {
            let va = eval_node(a, raw, cache, stack);
            if let Value::Err(e) = va {
                return Value::Err(e);
            }
            let vb = eval_node(b, raw, cache, stack);
            if let Value::Err(e) = vb {
                return Value::Err(e);
            }
            // Обе стороны числовые — сравниваем числом, иначе строками
            // без регистра (`"а" = "А"` истинно, как в Excel).
            match (va.as_num(), vb.as_num()) {
                (Ok(x), Ok(y)) => {
                    let b = match op {
                        Cmp::Eq => x == y,
                        Cmp::Ne => x != y,
                        Cmp::Lt => x < y,
                        Cmp::Le => x <= y,
                        Cmp::Gt => x > y,
                        Cmp::Ge => x >= y,
                    };
                    Value::Bool(b)
                }
                _ => {
                    let (x, y) = (va.display().to_lowercase(), vb.display().to_lowercase());
                    let b = match op {
                        Cmp::Eq => x == y,
                        Cmp::Ne => x != y,
                        Cmp::Lt => x < y,
                        Cmp::Le => x <= y,
                        Cmp::Gt => x > y,
                        Cmp::Ge => x >= y,
                    };
                    Value::Bool(b)
                }
            }
        }
        Node::Call(name, args) => eval_call(name, args, raw, cache, stack),
    }
}

/// Собирает значения аргумента: диапазон разворачивается в ячейки,
/// одиночная выражение — в одно значение.
fn collect_arg(
    node: &Node,
    raw: &HashMap<(usize, usize), String>,
    cache: &mut HashMap<(usize, usize), Value>,
    stack: &mut Vec<(usize, usize)>,
    out: &mut Vec<Value>,
) -> Result<(), Value> {
    match node {
        Node::Range(c0, r0, c1, r1) => {
            let cells = (c1 - c0 + 1) * (r1 - r0 + 1);
            if cells > MAX_RANGE_CELLS {
                return Err(Value::Err(EvalError::Value));
            }
            for r in *r0..=*r1 {
                for c in *c0..=*c1 {
                    out.push(eval_cell(raw, cache, r, c, stack));
                }
            }
            Ok(())
        }
        other => {
            out.push(eval_node(other, raw, cache, stack));
            Ok(())
        }
    }
}

/// Округление от нуля (как `f64::round`, оно «half away from zero» — то, что
/// делает Excel) и защита от `10f64.powi` с безумным количеством знаков.
fn round_to(x: f64, digits: i32) -> f64 {
    let digits = digits.clamp(-15, 15);
    let f = 10f64.powi(digits);
    (x * f).round() / f
}

fn eval_call(
    name: &str,
    args: &[Node],
    raw: &HashMap<(usize, usize), String>,
    cache: &mut HashMap<(usize, usize), Value>,
    stack: &mut Vec<(usize, usize)>,
) -> Value {
    let up = name.to_ascii_uppercase();
    if !matches!(
        up.as_str(),
        "SUM" | "AVERAGE" | "MIN" | "MAX" | "COUNT" | "ABS" | "ROUND" | "IF"
    ) {
        return Value::Err(EvalError::Name);
    }
    // Агрегаты: сначала собрать все значения (в т.ч. одиночные выражения).
    if matches!(up.as_str(), "SUM" | "AVERAGE" | "MIN" | "MAX" | "COUNT") {
        let mut values = Vec::new();
        for a in args {
            if let Err(e) = collect_arg(a, raw, cache, stack, &mut values) {
                return e;
            }
        }
        for v in &values {
            if let Value::Err(e) = v {
                return Value::Err(*e);
            }
        }
        // Логические и текст в диапазонах Excel не суммирует — считаем
        // только числа (осознанное упрощение, задокументировано выше).
        let nums: Vec<f64> = values
            .iter()
            .filter_map(|v| match v {
                Value::Num(x) => Some(*x),
                _ => None,
            })
            .collect();
        return match up.as_str() {
            "SUM" => Value::Num(nums.iter().sum()),
            "AVERAGE" => {
                if nums.is_empty() {
                    Value::Err(EvalError::Div0)
                } else {
                    Value::Num(nums.iter().sum::<f64>() / nums.len() as f64)
                }
            }
            "COUNT" => Value::Num(nums.len() as f64),
            "MIN" => Value::Num(nums.iter().cloned().fold(f64::INFINITY, f64::min)),
            "MAX" => Value::Num(nums.iter().cloned().fold(f64::NEG_INFINITY, f64::max)),
            _ => unreachable!(),
        };
    }

    match up.as_str() {
        "ABS" => {
            if args.len() != 1 {
                return Value::Err(EvalError::Syntax);
            }
            let v = eval_node(&args[0], raw, cache, stack);
            match v.as_num() {
                Ok(x) => Value::Num(x.abs()),
                Err(e) => Value::Err(e),
            }
        }
        "ROUND" => {
            if args.len() != 2 {
                return Value::Err(EvalError::Syntax);
            }
            let v = eval_node(&args[0], raw, cache, stack);
            let x = match v.as_num() {
                Ok(x) => x,
                Err(e) => return Value::Err(e),
            };
            let d = eval_node(&args[1], raw, cache, stack);
            let digits = match d.as_num() {
                Ok(d) => d.round() as i32,
                Err(e) => return Value::Err(e),
            };
            Value::Num(round_to(x, digits))
        }
        "IF" => {
            if args.len() < 2 || args.len() > 3 {
                return Value::Err(EvalError::Syntax);
            }
            let cond = eval_node(&args[0], raw, cache, stack);
            let truthy = match cond {
                Value::Err(e) => return Value::Err(e),
                Value::Bool(b) => b,
                Value::Num(x) => x != 0.0,
                Value::Text(t) => {
                    if t.trim().is_empty() {
                        false // пустая ячейка в условии = ложь, как в Excel
                    } else {
                        return Value::Err(EvalError::Value);
                    }
                }
            };
            // Ветки ленивые: невыбранная не вычисляется — иначе ссылка в
            // «мёртвой» ветке дала бы ложный #CYCLE!.
            if truthy {
                eval_node(&args[1], raw, cache, stack)
            } else if args.len() == 3 {
                eval_node(&args[2], raw, cache, stack)
            } else {
                Value::Bool(false)
            }
        }
        _ => unreachable!(),
    }
}

// ───────────────────────────── лист ─────────────────────────────

/// Сетка ячеек: сырой ввод + кэш вычисленных значений.
///
/// Ключ — `(row, col)`, оба с нуля. Пустая ячейка не хранится вовсе.
pub struct Sheet {
    raw: HashMap<(usize, usize), String>,
    cache: HashMap<(usize, usize), Value>,
}

impl Sheet {
    pub fn new() -> Self {
        Self {
            raw: HashMap::new(),
            cache: HashMap::new(),
        }
    }

    /// Пишет сырой ввод ячейки и сбрасывает весь кэш. Пустая строка удаляет
    /// ячейку. Окно зовёт на каждом коммите строки формулы и при загрузке
    /// файла (там кэш сбрасывается на каждую ячейку — на пустом листе это
    /// дёшево, а корректность важнее).
    pub fn set(&mut self, row: usize, col: usize, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            self.raw.remove(&(row, col));
        } else {
            self.raw.insert((row, col), text);
        }
        self.cache.clear();
    }

    /// Сырой ввод (без `=` у формул возвращается целиком, как в строке
    /// формулы). Пустая ячейка → `""`.
    pub fn raw(&self, row: usize, col: usize) -> &str {
        self.raw.get(&(row, col)).map(|s| s.as_str()).unwrap_or("")
    }

    /// Вычисленное значение (лениво + кэш). Пустая ячейка → `Text("")`,
    /// что в числовых контекстах означает 0 — как в Excel.
    pub fn value(&mut self, row: usize, col: usize) -> Value {
        let Sheet { raw, cache } = self;
        eval_cell(raw, cache, row, col, &mut Vec::new())
    }

    /// Все непустые ячейки — для сохранения в xlsx.
    pub fn cells(&self) -> &HashMap<(usize, usize), String> {
        &self.raw
    }
}

impl Default for Sheet {
    fn default() -> Self {
        Self::new()
    }
}

// ───────────────────────────── тесты ─────────────────────────────
//
// Первые тесты в проекте. `cargo test --lib` — быстрый и честный способ
// проверить формулы до того, как их увидит окно.

#[cfg(test)]
mod tests {
    use super::*;

    fn sheet_of(cells: &[((usize, usize), &str)]) -> Sheet {
        let mut s = Sheet::new();
        for ((r, c), v) in cells {
            s.set(*r, *c, *v);
        }
        s
    }

    /// Значение как число (тесты сравнивают с допуском: это f64).
    fn num(v: Value) -> f64 {
        match v {
            Value::Num(x) => x,
            other => panic!("ожидалось число, получено {other:?}"),
        }
    }

    fn near(v: Value, want: f64) {
        let got = num(v);
        assert!(
            (got - want).abs() < 1e-9,
            "ожидалось {want}, получено {got}"
        );
    }

    // ── арифметика ──

    #[test]
    fn precedence_and_parens() {
        let mut s = Sheet::new();
        s.set(0, 0, "=1+2*3");
        near(s.value(0, 0), 7.0);
        s.set(0, 0, "=(1+2)*3");
        near(s.value(0, 0), 9.0);
        s.set(0, 0, "=2^10");
        near(s.value(0, 0), 1024.0);
        s.set(0, 0, "=-2^2");
        near(s.value(0, 0), -4.0); // как в Python: степень раньше минуса
        s.set(0, 0, "=10/4");
        near(s.value(0, 0), 2.5);
    }

    #[test]
    fn scientific_notation_in_numbers() {
        let mut s = Sheet::new();
        s.set(0, 0, "=1e3+1");
        near(s.value(0, 0), 1001.0);
        s.set(0, 0, "=2.5E-1");
        near(s.value(0, 0), 0.25);
    }

    #[test]
    fn div_by_zero_is_excel_error() {
        let mut s = Sheet::new();
        s.set(0, 0, "=1/0");
        assert_eq!(s.value(0, 0), Value::Err(EvalError::Div0));
        // Пустой ячейки хватает для нуля и здесь:
        s.set(0, 1, "=1/B9");
        assert_eq!(s.value(0, 1), Value::Err(EvalError::Div0));
    }

    // ── ссылки и диапазоны ──

    #[test]
    fn refs_and_arithmetic() {
        let mut s = sheet_of(&[((0, 0), "10"), ((0, 1), "5")]);
        s.set(1, 0, "=A1+B1");
        near(s.value(1, 0), 15.0);
        s.set(1, 1, "=A1/B1");
        near(s.value(1, 1), 2.0);
        // Ссылка на пустую ячейку = 0:
        s.set(2, 0, "=Z9+1");
        near(s.value(2, 0), 1.0);
    }

    #[test]
    fn range_functions() {
        let mut s = sheet_of(&[
            ((0, 0), "1"),
            ((1, 0), "2"),
            ((2, 0), "3"),
            ((0, 1), "=A1+1"), // формула внутри диапазона учитывается
        ]);
        s.set(4, 0, "=SUM(A1:A3)");
        near(s.value(4, 0), 6.0);
        s.set(4, 1, "=SUM(A1:B3)");
        near(s.value(4, 1), 8.0); // 6 + 2(формула) + пустые
        s.set(5, 0, "=AVERAGE(A1:A3)");
        near(s.value(5, 0), 2.0);
        s.set(5, 1, "=MIN(A1:A3)");
        near(s.value(5, 1), 1.0);
        s.set(6, 0, "=MAX(A1:A3)");
        near(s.value(6, 0), 3.0);
        // COUNT считает только числа: пустые ячейки не в счёте. Диапазон
        // намеренно A1:A4 — в A5 уже лежит результат SUM, и он числом тоже
        // считался бы (formula-ячейки в COUNT входят, пустые — нет).
        s.set(6, 1, "=COUNT(A1:A4)");
        near(s.value(6, 1), 3.0);
        // Диапазон задом наперёд — нормализуется:
        s.set(7, 0, "=SUM(A3:A1)");
        near(s.value(7, 0), 6.0);
        // AVERAGE пустого диапазона — #DIV/0!, как в Excel. Диапазон D1:D5
        // гарантированно пуст, а сама формула лежит в B9 — вне диапазона:
        // попади она внутрь, получилась бы циклическая ссылка (её движок
        // тоже поймал бы, и это был бы уже не тест на деление на ноль).
        s.set(8, 1, "=AVERAGE(D1:D5)");
        assert_eq!(s.value(8, 1), Value::Err(EvalError::Div0));
    }

    #[test]
    fn error_inside_range_propagates() {
        let mut s = sheet_of(&[((0, 0), "1"), ((1, 0), "=1/0"), ((2, 0), "3")]);
        s.set(3, 0, "=SUM(A1:A3)");
        assert_eq!(s.value(3, 0), Value::Err(EvalError::Div0));
    }

    // ── функции ──

    #[test]
    fn abs_round_and_unknown_function() {
        let mut s = sheet_of(&[((0, 0), "-3.7")]);
        s.set(1, 0, "=ABS(A1)");
        near(s.value(1, 0), 3.7);
        s.set(1, 1, "=ROUND(A1;0)");
        near(s.value(1, 1), -4.0); // округление от нуля
        s.set(2, 0, "=ROUND(2.5;0)");
        near(s.value(2, 0), 3.0);
        s.set(2, 1, "=ROUND(1234;2)");
        near(s.value(2, 1), 1234.0);
        s.set(3, 0, "=FOO(1)");
        assert_eq!(s.value(3, 0), Value::Err(EvalError::Name));
        s.set(3, 1, "=ABS()");
        assert_eq!(s.value(3, 1), Value::Err(EvalError::Syntax));
    }

    #[test]
    fn if_function_is_lazy_and_takes_comma_or_semicolon() {
        let mut s = sheet_of(&[((0, 0), "10")]);
        s.set(1, 0, "=IF(A1>5;\"big\";\"small\")");
        assert_eq!(s.value(1, 0), Value::Text("big".into()));
        s.set(1, 1, "=IF(A1>50,\"big\",\"small\")"); // запятая тоже работает
        assert_eq!(s.value(1, 1), Value::Text("small".into()));
        s.set(2, 0, "=IF(A1>=10;1;0)");
        near(s.value(2, 0), 1.0);
        s.set(2, 1, "=IF(A1<>10;1;0)");
        near(s.value(2, 1), 0.0);
        // Ленивость: в «мёртвой» ветке цикл не считается ошибкой.
        s.set(3, 0, "=IF(1;0;B5)"); // B5 вообще не существует
        near(s.value(3, 0), 0.0);
        // Второй аргумент обязателен:
        s.set(3, 1, "=IF(1)");
        assert_eq!(s.value(3, 1), Value::Err(EvalError::Syntax));
    }

    #[test]
    fn text_and_comparisons() {
        let mut s = sheet_of(&[((0, 0), "abc"), ((0, 1), "10")]);
        // Текст в арифметике — #VALUE!:
        s.set(1, 0, "=A1+1");
        assert_eq!(s.value(1, 0), Value::Err(EvalError::Value));
        // Числоподобный текст склоняется:
        s.set(1, 1, "=\"42\"+1");
        near(s.value(1, 1), 43.0);
        // Строковое сравнение без регистра:
        s.set(2, 0, "=\"abc\"=\"ABC\"");
        assert_eq!(s.value(2, 0), Value::Bool(true));
        // Конкатенация:
        s.set(2, 1, "=\"x=\"&B1");
        assert_eq!(s.value(2, 1), Value::Text("x=10".into()));
        // Синтаксис:
        s.set(3, 0, "=1+");
        assert_eq!(s.value(3, 0), Value::Err(EvalError::Syntax));
        s.set(3, 1, "=(1+2");
        assert_eq!(s.value(3, 1), Value::Err(EvalError::Syntax));
    }

    // ── циклы и кэш ──

    #[test]
    fn direct_cycle_detected_both_ways() {
        let mut s = sheet_of(&[((0, 0), "=B1"), ((0, 1), "=A1")]);
        assert_eq!(s.value(0, 0), Value::Err(EvalError::Cycle));
        // Независимо от того, с какой ячейки зашли:
        assert_eq!(s.value(0, 1), Value::Err(EvalError::Cycle));
        // Самоссылка:
        s.set(2, 0, "=A3+1");
        assert_eq!(s.value(2, 0), Value::Err(EvalError::Cycle));
    }

    #[test]
    fn diamond_dependency_is_not_a_false_cycle() {
        // D1 = E1 + F1, F1 = E1 * 2 — граф без циклов, но E1 посещается
        // дважды: без кэша/стека это выглядело бы как ложный цикл.
        // Столбцы: A=0 … D=3, E=4, F=5.
        let mut s = sheet_of(&[
            ((0, 4), "=1+1"),   // E1 = 2 (формула, чтобы E1 тоже была узлом графа)
            ((0, 5), "=E1*2"),  // F1 = 4
            ((0, 3), "=E1+F1"), // D1 = 6
        ]);
        near(s.value(0, 3), 6.0);
        near(s.value(0, 5), 4.0);
        near(s.value(0, 4), 2.0);
        // И наоборот — сначала листья, потом корень:
        s.set(1, 4, "41");        // E2
        s.set(1, 5, "=E2*0+1");   // F2 = 1 (тоже зависит от E2 — граф «ромбом»)
        s.set(1, 3, "=E2+F2");    // D2 = 42
        near(s.value(1, 3), 42.0);
    }

    #[test]
    fn set_clears_cache_and_raw() {
        let mut s = sheet_of(&[((0, 0), "=1+1")]);
        near(s.value(0, 0), 2.0);
        s.set(0, 0, "=2+2");
        near(s.value(0, 0), 4.0); // иначе старый кэш соврал бы
        s.set(0, 0, "");
        assert_eq!(s.raw(0, 0), "");
        assert_eq!(s.value(0, 0), Value::Text(String::new()));
        assert!(s.cells().is_empty());
    }

    // ── классификация и формат ──

    #[test]
    fn classify_input() {
        assert_eq!(classify("42"), CellInput::Number(42.0));
        assert_eq!(classify(" 42 "), CellInput::Number(42.0));
        assert_eq!(classify("3.14"), CellInput::Number(3.14));
        assert_eq!(classify(""), CellInput::Empty);
        assert_eq!(classify("   "), CellInput::Empty);
        assert_eq!(
            classify("=SUM(A1:A2)"),
            CellInput::Formula("SUM(A1:A2)".into())
        );
        // Пробел перед `=` — это текст, Excel тоже не считает формулой:
        assert_eq!(classify(" =1+1"), CellInput::Text(" =1+1".into()));
        // `inf` по parseFloat был бы числом — Excel показывает текст:
        assert_eq!(classify("inf"), CellInput::Text("inf".into()));
        assert_eq!(classify("007"), CellInput::Number(7.0));
    }

    #[test]
    fn number_formatting() {
        assert_eq!(fmt_num(2.0), "2");
        assert_eq!(fmt_num(-0.0), "0");
        assert_eq!(fmt_num(2.5), "2.5");
        assert_eq!(fmt_num(1.0 / 3.0), "0.333333");
        assert_eq!(fmt_num(1e15 * 2.0), "2000000000000000");
        assert_eq!(Value::Err(EvalError::Div0).to_string(), "#DIV/0!");
        assert_eq!(Value::Bool(true).to_string(), "TRUE");
        assert_eq!(Value::Num(10.0).to_string(), "10");
    }

    #[test]
    fn column_and_cell_names() {
        assert_eq!(col_name(0), "A");
        assert_eq!(col_name(25), "Z");
        assert_eq!(col_name(26), "AA");
        assert_eq!(col_name(51), "AZ");
        assert_eq!(col_name(52), "BA");
        assert_eq!(col_name(701), "ZZ");
        assert_eq!(col_name(702), "AAA");
        assert_eq!(cell_name(0, 0), "A1");
        assert_eq!(cell_name(1, 2), "B3");
        // Разбор ссылок:
        assert_eq!(parse_cell_ident("A1"), Some((0, 0)));
        assert_eq!(parse_cell_ident("b12"), Some((1, 11)));
        assert_eq!(parse_cell_ident("ZZ100"), Some((701, 99)));
        assert_eq!(parse_cell_ident("A0"), None); // строк с нулём нет
        assert_eq!(parse_cell_ident("AB"), None); // цифр нет — это не ссылка
        assert_eq!(parse_cell_ident("AB12X"), None); // мусор в хвосте
    }

    #[test]
    fn formula_roundtrip_in_xlsx_style() {
        // Формула из xlsx приходит без `=` — окно добавляет его само.
        let mut s = Sheet::new();
        s.set(0, 0, "1");
        s.set(1, 0, "2");
        s.set(2, 0, "=SUM(A1:A2)");
        near(s.value(2, 0), 3.0);
        let stored = s.raw(2, 0).to_string();
        s.set(3, 0, stored);
        near(s.value(3, 0), 3.0);
    }
}
