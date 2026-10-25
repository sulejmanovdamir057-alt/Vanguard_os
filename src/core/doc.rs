//! Движок документов — «Кофис», этап 2: замена Word на Rust.
//!
//! Хранение — текст с markdown-подмножеством (тот же принцип, что у `.md`,
//! но с урезанным набором): это и есть «формат документа». Из него
//! строится отрисовка в окне, из него же пишется настоящий `.docx`
//! (ZIP + OOXML), в него же разбирается чужой `.docx`.
//!
//! # Подмножество разметки
//!
//! - `# `, `## `, `### ` — заголовки 1–3 уровней (в файле docx —
//!   `w:outlineLvl` + прямое форматирование, не ссылка на styles.xml);
//! - `**текст**` — жирный;
//! - `*текст*` — курсив;
//! - `\n` — конец абзаца (каждая строка = `<w:p>` в docx).
//!
//! # Что здесь сознательно упрощено
//!
//! - уровни заголовков выше третьего при чтении.docx ужимаются до `###`;
//! - списки Word (`w:numPr`), таблицы, картинки, стили абзацев Ignored —
//!   текст идёт подряд (у любой замены Word это этап-3+);
//! - `<w:br>` (мягкий перенос внутри абзаца) при чтении становится `\n`,
//!   то есть при обратной записи — новым абзацем;
//! - незакрытые `**`/`*` в строке работают как toggle до её конца:
//!   формат применяется, маркер съедается — при следующей записи он
//!   вернётся закрытым (нормализация, а не потеря).
//!
//! # Ловушки формата, ради которых весь этот модуль существует
//!
//! - **docx пишется руками, не строкой-шаблоном с `<` в тексте**: текст
//!   экранируется [`xml_escape`] — иначе `a < b` сломает весь document.xml;
//! - **`w:b` без атрибута = ВКЛЮЧЕНО**, а `w:b w:val="0"` = выключено —
//!   это не то же самое, что «наличие тега», и Word так и пишет;
//! - **ZIP только с `deflate`** — см. `Cargo.toml`: дефолт-фичи zip
//!   (aes/bzip2/lzma/zstd) включаются union'ом на все крейты сразу, а Word
//!   и LibreOffice сжимают docx именно deflate;
//! - ZIP-запись идёт в `Write + Seek` — ради тестов round-trip без файлов
//!   на диске ([`text_to_docx`] работает и в `Cursor<Vec<u8>>`).

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, Write};
use std::path::Path;

use quick_xml::events::Event;
use quick_xml::Reader;

// ─────────────────────────────── разметка ─────────────────────────────────

/// Один непрерывный участок строки с одинаковым инлайн-форматом.
///
/// `text` — срез исходной строки: маркеры `**`/`*` уже съедены, поэтому
/// конкатенация всех спанов строки + её заголовочный префикс даёт ровно
/// то, что реально рисуется (галея не должна отличаться от текста —
/// иначе поедут позиции курсора; см. `app/document.rs`).
#[derive(Debug, Clone, PartialEq)]
pub struct Span<'a> {
    pub text: &'a str,
    pub bold: bool,
    pub italic: bool,
}

/// Инлайн-разметка одной строки: последовательный проход, `**` важнее `*`,
/// незакрытый маркер держится до конца строки (см. шапку модуля).
///
/// Никаких аллокаций — спаны ссылаются на `line`.
pub fn parse_inline(line: &str) -> Vec<Span<'_>> {
    let mut spans = Vec::new();
    let bytes = line.as_bytes();
    let mut bold = false;
    let mut italic = false;
    let mut seg_start = 0usize;
    let mut i = 0usize;
    // Замыкание здесь нельзя: оно держит `&seg_start`, а цикл этот же
    // `seg_start` переписывает. Поэтому обычный макрос (по сути — inline).
    macro_rules! flush {
        ($end:expr) => {
            if $end > seg_start {
                spans.push(Span {
                    text: &line[seg_start..$end],
                    bold,
                    italic,
                });
            }
        };
    }
    while i < bytes.len() {
        // `**` — двойная звезда, приоритет над одиночной.
        if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            flush!(i);
            bold = !bold;
            i += 2;
            seg_start = i;
        } else if bytes[i] == b'*' {
            flush!(i);
            italic = !italic;
            i += 1;
            seg_start = i;
        } else {
            // Пропускаем один байт — многобайтовые символы (кириллица)
            // внутри UTF-8 не могут начинаться с байта `*`, так что
            // на границах многобайтовых последовательностей мы не стоим.
            i += 1;
        }
    }
    flush!(bytes.len());
    spans
}

/// Строка → уровень заголовка (0 = обычный абзац, 1–3 = `#`–`###`) и спаны.
///
/// Префикс требует пробела после решёток (`#заголовок` — это текст), как в
/// CommonMark. Больше трёх решёток → уровень 3 (см. упрощения в шапке).
pub fn parse_line(line: &str) -> (u8, Vec<Span<'_>>) {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if hashes > 0 && hashes <= 6 && line.as_bytes().get(hashes) == Some(&b' ') {
        let level = hashes.min(3) as u8;
        // +1 за пробел: срезаем "### " целиком.
        return (level, parse_inline(&line[hashes + 1..]));
    }
    (0, parse_inline(line))
}

/// Спецсимволы XML для вставки текста/атрибутов в document.xml.
///
/// Без этого `a < b & c` из документа превращается в битый XML, и Word
/// откажется открывать весь файл. `"` и `'` — в атрибутах (`w:val`).
pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

// ─────────────────────────────── чтение ───────────────────────────────────

/// `.docx` → текст с markdown-подмножеством.
///
/// Читается один лист `word/document.xml` (первый `<w:p>` — абзац, `<w:t>` —
/// текст, `<w:b>`/`<w:i>` — формат run'а, `w:pStyle val="HeadingN"` —
/// уровень). Формат переносится маркерами прямо на лету: два подряд
/// bold-run'а не дадут `**a****b**`, потому что маркер открывается только
/// при смене состояния относительно уже открытого ([`DocxState::out_b`]).
pub fn docx_to_text(r: impl Read + Seek) -> Result<String, String> {
    let mut zip = zip::ZipArchive::new(r).map_err(|e| format!("не ZIP-архив: {e}"))?;
    let file = zip
        .by_name("word/document.xml")
        .map_err(|e| format!("в архиве нет word/document.xml: {e}"))?;

    let mut st = DocxState::default();
    let mut reader = Reader::from_reader(BufReader::new(file));
    let mut buf = Vec::with_capacity(4096);
    loop {
        let ev = match reader.read_event_into(&mut buf) {
            Ok(ev) => ev,
            Err(e) => return Err(format!("document.xml не разбирается: {e}")),
        };
        match &ev {
            Event::Start(e) | Event::Empty(e) => {
                // Ловушка OOXML: `<w:p/>` — самозакрывающийся ПУСТОЙ абзац.
                // `Event::Empty` несёт тот же BytesStart, что и Start, но
                // закрывающего </w:p> уже не будет — обрабатываем как пару.
                let is_empty = matches!(&ev, Event::Empty(_));
                let ln = e.local_name(); // LocalName — временный, держим в переменной
                let name = ln.as_ref(); // &str, без аллокации
                match name {
                    "p" => {
                        st.start_p();
                        if is_empty {
                            st.end_p();
                        }
                    }
                    "pStyle" => {
                        if let Some(v) = attr_val(e, "val") {
                            st.set_style(&v);
                        }
                    }
                    "outlineLvl" => {
                        if let Some(v) = attr_val(e, "val") {
                            st.set_outline(&v);
                        }
                    }
                    "r" => st.start_r(),
                    "b" => st.set_flag(true, flag_on(e)),
                    "i" => st.set_flag(false, flag_on(e)),
                    "t" => {
                        st.in_text = !is_empty;
                    }
                    // tab/br стоят ВНУТРИ <w:r>, но ВНЕ <w:t> — пишем в
                    // run_text напрямую, минуя проверку in_text.
                    "tab" => st.run_text.push('\t'),
                    "br" => st.run_text.push('\n'),
                    // `rPr`, `pPr`, `body`, `document` и прочее — прозрачны.
                    _ => {}
                }
                if is_empty && name == "r" {
                    st.end_r();
                }
            }
            Event::Text(t) => {
                if st.in_text {
                    st.push_text(&t.xml10_content());
                }
            }
            Event::End(e) => match e.local_name().as_ref() {
                "p" => st.end_p(),
                "r" => st.end_r(),
                "t" => st.in_text = false,
                _ => {}
            },
            // Ловушка quick-xml 0.42: сущности (`&amp;`, `&#65;`) НЕ приходят
            // внутри Event::Text — это отдельное событие GeneralRef, несущее
            // имя между `&` и `;`. Проглоченное молча — текст терял бы все
            // `<`, `&` и кавычки чужого документа.
            Event::GeneralRef(r) => {
                if st.in_text {
                    let decoded = decode_entity(r.as_ref());
                    st.push_text(&decoded);
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    // Оборванный файл без </w:p> — закрыть висящий абзац, но не добавлять
    // пустую строку после корректно законченного (иначе round-trip получает
    // лишний \n в конце).
    st.finish();
    Ok(st.lines.join("\n"))
}

/// Атрибут элемента по локальному имени (`w:val` → `val`).
fn attr_val(e: &quick_xml::events::BytesStart<'_>, key: &str) -> Option<String> {
    for a in e.attributes().with_checks(false).flatten() {
        if a.key.local_name().as_ref() == key {
            return Some(a.value.to_string());
        }
    }
    None
}

/// `<w:b/>` и `<w:b w:val="1"/>` — вкл.; `<w:b w:val="0"/>` и
/// `<w:b w:val="false"/>` — выкл. (ловушка OOXML, см. шапку модуля).
fn flag_on(e: &quick_xml::events::BytesStart<'_>) -> bool {
    match attr_val(e, "val") {
        None => true,
        Some(v) => !matches!(v.as_str(), "0" | "false" | "off" | "none"),
    }
}

/// Состояние разбора одного document.xml.
///
/// Спаны копятся **владельческими** и только в конце абзаца превращаются в
/// маркеры ([`DocxState::end_p`]). Стриминговая схема «открыть/закрыть по
/// мере чтения» здесь непригодна: закрытие в конце каждого run'а даёт
/// `**жирный и **` вместо `**жирный** и `, а откладывание закрытия —
/// `***курсив*` при смене формата посреди строки.
#[derive(Default)]
struct DocxState {
    /// Собираемые строки готовых абзацев.
    lines: Vec<String>,
    /// Спаны ТЕКУЩЕГО абзаца: (текст, bold, italic).
    spans: Vec<(String, bool, bool)>,
    /// Текущий уровень заголовка (задан pStyle/outlineLvl этого абзаца).
    level: u8,
    /// Формат текущего run'а.
    run_bold: bool,
    run_italic: bool,
    /// Текущий run накапливается сюда (склеивает `<w:t>` и сущности).
    run_text: String,
    /// Внутри `<w:t>`?
    in_text: bool,
    /// Внутри `<w:r>`? (флаги pPr игнорируются вне run'а)
    in_r: bool,
    /// Открыт `<w:p>` и ещё не закрыт — иначе финальный `end_p` добавил бы
    /// пустую строку после корректно законченного документа.
    in_p: bool,
}

impl DocxState {
    fn start_p(&mut self) {
        self.spans.clear();
        self.level = 0;
        self.in_r = false;
        self.in_text = false;
        self.in_p = true;
        self.run_text.clear();
    }
    fn start_r(&mut self) {
        // rPr идёт ПОСЛЕ <w:r>, поэтому сброс флагов здесь корректен:
        // следующие b/i будут внутри этого run'а.
        self.in_r = true;
        self.run_bold = false;
        self.run_italic = false;
        self.run_text.clear();
        self.in_text = false;
    }
    fn set_flag(&mut self, bold: bool, on: bool) {
        if self.in_r {
            if bold {
                self.run_bold = on;
            } else {
                self.run_italic = on;
            }
        }
    }
    fn set_style(&mut self, val: &str) {
        // "Heading1".."Heading9" → уровень, "Title" → 1; всё прочное — абзац.
        if let Some(n) = val.strip_prefix("Heading") {
            if let Ok(k) = n.parse::<u8>() {
                self.level = k.clamp(1, 3);
            }
        } else if val == "Title" {
            self.level = 1;
        }
    }
    fn set_outline(&mut self, val: &str) {
        // w:outlineLvl в пPr — второй (более надёжный) признак заголовка:
        // отсчёт с нуля, отрицательные значения = «не заголовок».
        if let Ok(k) = val.parse::<u8>() {
            if k < 3 {
                self.level = k + 1;
            }
        }
    }
    fn push_text(&mut self, s: &str) {
        if self.in_text {
            self.run_text.push_str(s);
        }
    }
    /// Закрыть run: приклеить его текст к предыдущему спану, если формат
    /// совпал — тогда два подряд bold-run'а не дадут `**aa****bb**`.
    fn end_r(&mut self) {
        if !self.run_text.is_empty() {
            let t = std::mem::take(&mut self.run_text);
            match self.spans.last_mut() {
                Some(last) if last.1 == self.run_bold && last.2 == self.run_italic => {
                    last.0.push_str(&t);
                }
                _ => self.spans.push((t, self.run_bold, self.run_italic)),
            }
        }
        self.run_text.clear();
        self.in_r = false;
        self.in_text = false;
    }
    fn end_p(&mut self) {
        if self.in_r {
            self.end_r();
        }
        let mut line = String::new();
        if self.level > 0 {
            line.push_str(&"#".repeat(self.level as usize));
            line.push(' ');
        }
        // Порядок маркеров: bold снаружи, italic внутри — чтобы вложенные
        // маркеры не перекрестились (***x***).
        for (text, bold, italic) in &self.spans {
            if text.is_empty() {
                continue;
            }
            if *bold {
                line.push_str("**");
            }
            if *italic {
                line.push('*');
            }
            line.push_str(text);
            if *italic {
                line.push('*');
            }
            if *bold {
                line.push_str("**");
            }
        }
        self.lines.push(line);
        self.spans.clear();
        self.level = 0;
        self.in_p = false;
    }
    /// Закрыть висящий абзац оборванного файла; для корректно законченного —
    /// no-op (иначе round-trip получает лишний `\n` в конце).
    fn finish(&mut self) {
        if self.in_p {
            self.end_p();
        }
    }
}

/// Имя сущности из `Event::GeneralRef` (то, что между `&` и `;`) → символ.
///
/// Неизвестная сущность (DTD чужого файла) возвращается как есть, с `&` и
/// `;` — это лучше, чем молча выброшенный текст.
fn decode_entity(name: &str) -> String {
    match name {
        "amp" => "&".to_string(),
        "lt" => "<".to_string(),
        "gt" => ">".to_string(),
        "quot" => "\"".to_string(),
        "apos" => "'".to_string(),
        // Числовые: `#65` или `#x41`.
        n if n.starts_with('#') => {
            let rest = &n[1..];
            let code = match rest.strip_prefix('x').or_else(|| rest.strip_prefix('X')) {
                Some(hex) => u32::from_str_radix(hex, 16).ok(),
                None => rest.parse::<u32>().ok(),
            };
            code.and_then(char::from_u32)
                .map(|c| c.to_string())
                .unwrap_or_else(|| format!("&{name};"))
        }
        other => format!("&{other};"),
    }
}

// ─────────────────────────────── запись ───────────────────────────────────

/// Обвязка для записи: файл → буферизованный writer под ZIP.
pub fn write_docx(path: &Path, text: &str) -> Result<(), String> {
    let f = File::create(path).map_err(|e| format!("не создаётся: {e}"))?;
    text_to_docx(BufWriter::new(f), text)
}

/// Текст с markdown-подмножеством → настоящий `.docx`.
///
/// Принимает `Write + Seek`, чтобы тесты писали в `Cursor<Vec<u8>>` и читали
/// обратно без файловой системы.
///
/// Пакет — минимально валидный OOXML: `[Content_Types].xml` + `_rels/.rels`
/// + `word/document.xml`. Заголовки пишутся **прямым форматированием**
/// (`w:outlineLvl` + `w:b` + `w:sz` в rPr), а не ссылкой на styles.xml —
/// так Word навигатор не построит, но откроет файл любой версией без
/// дописывания стилей.
pub fn text_to_docx(mut w: impl Write + Seek, text: &str) -> Result<(), String> {
    let mut zip = zip::ZipWriter::new(&mut w);
    // Deflated — единственный включённый в Cargo.toml метод; он же дефолт.
    let opts = zip::write::SimpleFileOptions::default();

    zip.start_file("[Content_Types].xml", opts)
        .map_err(|e| format!("zip: {e}"))?;
    zip.write_all(CONTENT_TYPES.as_bytes())
        .map_err(|e| format!("zip: {e}"))?;

    zip.start_file("_rels/.rels", opts)
        .map_err(|e| format!("zip: {e}"))?;
    zip.write_all(RELS.as_bytes())
        .map_err(|e| format!("zip: {e}"))?;

    zip.start_file("word/document.xml", opts)
        .map_err(|e| format!("zip: {e}"))?;
    zip.write_all(build_document_xml(text).as_bytes())
        .map_err(|e| format!("zip: {e}"))?;

    zip.finish().map_err(|e| format!("zip не дописан: {e}"))?;
    Ok(())
}

/// Сборка word/document.xml из текста.
///
/// Каждая строка — один `<w:p>`; заголовок получает `<w:pPr>` c
/// `w:pStyle` (`Heading1`..`Heading3`, по нему Word строит навигатор) **и**
/// `w:outlineLvl` (уровень − 1, так как в OOXML отсчёт с нуля) — два признака
/// вместо одного, потому что styles.xml в пакете нет и на прямое
/// форматирование придётся положиться. Кегль заголовка задаётся
/// прямым форматированием в rPr каждого run'а — без ссылки на стили.
fn build_document_xml(text: &str) -> String {
    let mut out = String::from(HEADER);
    out.push_str("<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>");
    for line in text.split('\n') {
        let (level, spans) = parse_line(line);
        out.push_str("<w:p>");
        if level > 0 {
            let sz = match level {
                1 => 32, // half-points: 16 pt
                2 => 26, // 13 pt
                _ => 24, // 12 pt
            };
            out.push_str(&format!(
                "<w:pPr><w:pStyle w:val=\"Heading{level}\"/><w:outlineLvl w:val=\"{}\"/></w:pPr>",
                level - 1
            ));
            for sp in &spans {
                push_run(&mut out, sp, Some(sz));
            }
            if spans.iter().all(|s| s.text.is_empty()) {
                // Пустой заголовок: пустой run с кеглем, чтобы строка была.
                out.push_str("<w:r><w:rPr><w:b/><w:sz w:val=\"");
                out.push_str(&sz.to_string());
                out.push_str("\"/></w:rPr><w:t></w:t></w:r>");
            }
        } else {
            for sp in &spans {
                push_run(&mut out, sp, None);
            }
        }
        out.push_str("</w:p>");
    }
    out.push_str("</w:body></w:document>");
    out
}

/// Один run: `w:rPr` только когда есть что сказать (b/i/кегль).
fn push_run(out: &mut String, sp: &Span<'_>, size: Option<u16>) {
    if sp.text.is_empty() {
        return;
    }
    if sp.bold || sp.italic || size.is_some() {
        out.push_str("<w:r><w:rPr>");
        if sp.bold {
            out.push_str("<w:b/>");
        }
        if sp.italic {
            out.push_str("<w:i/>");
        }
        if let Some(sz) = size {
            out.push_str(&format!("<w:sz w:val=\"{sz}\"/>"));
        }
        out.push_str("</w:rPr>");
    } else {
        out.push_str("<w:r>");
    }
    // xml:space="preserve" — иначе Word поедет пробелы по краям.
    out.push_str("<w:t xml:space=\"preserve\">");
    out.push_str(&xml_escape(sp.text));
    out.push_str("</w:t></w:r>");
}

const HEADER: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";

const CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>
"#;

const RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>
"#;

// ─────────────────────────────── файлы ────────────────────────────────────

/// Лимит открываемого документа — тот же, что у «Таблицы».
pub const MAX_DOC_BYTES: u64 = 8 * 1024 * 1024;

/// `.docx` → строка; всё остальное (`.md`, `.txt`) — просто текст.
pub fn read_document(path: &str) -> Result<String, String> {
    let ext = Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let meta = std::fs::metadata(path).map_err(|e| format!("нет файла: {e}"))?;
    if meta.len() > MAX_DOC_BYTES {
        return Err(format!(
            "файл больше {} МиБ — читаем только до {} МиБ.",
            MAX_DOC_BYTES / (1024 * 1024),
            MAX_DOC_BYTES / (1024 * 1024)
        ));
    }
    match ext.as_str() {
        "docx" | "docm" => {
            let f = File::open(path).map_err(|e| format!("не открывается: {e}"))?;
            docx_to_text(f)
        }
        "md" | "txt" | "" => {
            let bytes = std::fs::read(path).map_err(|e| format!("не читается: {e}"))?;
            // Белый список BOM — как у CSV в «Таблице»; без BOM — UTF-8
            // с потерей (только чтение, оригинал не трогаем).
            let s = strip_bom(&bytes);
            Ok(String::from_utf8_lossy(s).into_owned())
        }
        _ => Err(format!("«.{ext}» не поддерживается — нужны .docx, .md или .txt.")),
    }
}

/// Строка → файл: `.docx` через движок, остальное — как есть (UTF-8).
pub fn write_document(path: &str, text: &str) -> Result<(), String> {
    let ext = Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "docx" | "docm" => write_docx(Path::new(path), text),
        "md" | "txt" | "" => {
            std::fs::write(path, text).map_err(|e| format!("не записался: {e}"))
        }
        _ => Err(format!(
            "расширение должно быть .docx, .md или .txt — по нему выбирается формат."
        )),
    }
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF][..]) {
        return rest;
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE][..]) {
        return rest; // UTF-16LE дальше некорректно разберём — но BOM снимем
    }
    bytes
}

// ─────────────────────────────── тесты ────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// round-trip без файлов: текст → docx (в памяти) → текст.
    fn roundtrip(text: &str) -> String {
        let mut buf = Cursor::new(Vec::new());
        text_to_docx(&mut buf, text).expect("запись docx");
        let back = docx_to_text(Cursor::new(buf.into_inner())).expect("чтение docx");
        back
    }

    #[test]
    fn inline_bold_italic() {
        let sp = parse_inline("до **жирный** и *курсив* после");
        let texts: Vec<&str> = sp.iter().map(|s| s.text).collect();
        assert_eq!(texts, vec!["до ", "жирный", " и ", "курсив", " после"]);
        assert!(!sp[0].bold);
        assert!(sp[1].bold && !sp[1].italic);
        assert!(sp[3].italic && !sp[3].bold);
        // Конкатенация спанов = исходная строка без маркеров — инвариант
        // для галеи (позиции курсора считаются по тексту, см. шапку).
        assert_eq!(
            sp.iter().map(|s| s.text).collect::<String>(),
            "до жирный и курсив после"
        );
    }

    #[test]
    fn inline_double_star_priority() {
        // `***x***` = bold+italic внутри, `**` не должен съесть часть `*`.
        let sp = parse_inline("***x***");
        assert_eq!(sp.len(), 1);
        assert!(sp[0].bold && sp[0].italic);
        assert_eq!(sp[0].text, "x");
    }

    #[test]
    fn inline_unclosed_is_toggle() {
        let sp = parse_inline("а **б в");
        assert_eq!(sp.len(), 2);
        assert!(!sp[0].bold);
        assert!(sp[1].bold);
        assert_eq!(sp[1].text, "б в");
    }

    #[test]
    fn line_heading_levels() {
        assert_eq!(parse_line("# З").0, 1);
        assert_eq!(parse_line("### З").0, 3);
        // Больше трёх — ужимается до 3 (упрощение из шапки).
        assert_eq!(parse_line("###### З").0, 3);
        // Без пробела после решёток — не заголовок (как в CommonMark).
        assert_eq!(parse_line("#З").0, 0);
        assert_eq!(parse_line("обычный").0, 0);
        // Заголовок с форматом внутри.
        let (lvl, sp) = parse_line("## **жирный**");
        assert_eq!(lvl, 2);
        assert!(sp[0].bold);
        assert_eq!(sp[0].text, "жирный");
    }

    #[test]
    fn xml_escape_basics() {
        assert_eq!(xml_escape("a < b & c"), "a &lt; b &amp; c");
        assert_eq!(xml_escape("<w:t x=\"y\">"), "&lt;w:t x=&quot;y&quot;&gt;");
    }

    #[test]
    fn roundtrip_plain() {
        let src = "Просто текст\nВторая строка";
        assert_eq!(roundtrip(src), src);
    }

    #[test]
    fn roundtrip_headings_and_format() {
        // Заголовок: наружу `## `, bold внутри — маркер сохраняется.
        let src = "# Заголовок\nОбычный **жирный** и *курсив*\nконец";
        assert_eq!(roundtrip(src), src);
    }

    #[test]
    fn roundtrip_xml_specials() {
        let src = "a < b & c \"d\"\nтег <w:p> в тексте";
        assert_eq!(roundtrip(src), src);
    }

    #[test]
    fn roundtrip_empty_lines() {
        // Пустые строки = пустые абзацы, двойной перенос должен дожить.
        let src = "до\n\nпосле";
        assert_eq!(roundtrip(src), src);
    }

    #[test]
    fn read_two_bold_runs_no_double_markers() {
        // Два подряд bold run'а в чужом docx → один маркер-пара, не ****.
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>\
<w:p><w:r><w:rPr><w:b/></w:rPr><w:t xml:space=\"preserve\">aa </w:t></w:r>\
<w:r><w:rPr><w:b/></w:rPr><w:t xml:space=\"preserve\">bb</w:t></w:r></w:p>\
</w:body></w:document>";
        let text = docx_from_xml(xml);
        assert_eq!(text, "**aa bb**");
    }

    #[test]
    fn read_heading_and_val_off() {
        // w:pStyle → `# `, а w:b w:val="0" — ВЫКЛЮЧЕНО, несмотря на тег.
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>\
<w:p><w:pPr><w:pStyle w:val=\"Heading1\"/></w:pPr><w:r><w:t>Заголовок</w:t></w:r></w:p>\
<w:p><w:r><w:rPr><w:b w:val=\"0\"/><w:i/></w:rPr><w:t>курсив</w:t></w:r></w:p>\
</w:body></w:document>";
        let text = docx_from_xml(xml);
        assert_eq!(text, "# Заголовок\n*курсив*");
    }

    #[test]
    fn read_not_zip_is_error() {
        let err = docx_to_text(Cursor::new("это не zip".as_bytes().to_vec())).unwrap_err();
        assert!(err.contains("не ZIP"), "неожиданная ошибка: {err}");
    }

    #[test]
    fn read_zip_without_document_is_error() {
        // Валидный ZIP, но без word/document.xml.
        let mut buf = Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("readme.txt", opts).unwrap();
            z.write_all(b"hi").unwrap();
            z.finish().unwrap();
        }
        let err = docx_to_text(Cursor::new(buf.into_inner())).unwrap_err();
        assert!(err.contains("document.xml"), "неожиданная ошибка: {err}");
    }

    /// Сборка document.xml вручную → в zip → чтение: так тесты проверяют
    /// разбор чужого XML, не полагаясь на собственную запись.
    fn docx_from_xml(document_xml: &str) -> String {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("word/document.xml", opts).unwrap();
            z.write_all(document_xml.as_bytes()).unwrap();
            z.finish().unwrap();
        }
        docx_to_text(Cursor::new(buf.into_inner())).unwrap()
    }
}
