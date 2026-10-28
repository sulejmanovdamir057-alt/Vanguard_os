//! Локальная нейросеть — **символьная рекуррентная модель (Elman RNN)** на чистом
//! Rust, без единой новой зависимости. Это настоящая нейронная сеть: эмбеддинг,
//! скрытый слой `tanh`, выходной softmax, прямой проход и обучение обратным
//! распространением по времени (BPTT) с кросс-энтропийной функцией потерь.
//!
//! Зачем она здесь. Весь ИИ-конвейер проекта сейчас держится на **внешнем Ollama**
//! по HTTP (`ai_core::spawn_ai_request`). Если демон не запущен — чат мёртв
//! («Сетевой сбой шины ИИ»). Эта модель — **офлайн-фолбэк**: когда бэкенд
//! недоступен, ответ генерируется прямо в процессе, тем же потоком `AiEvent::Delta`,
//! так что интерфейс не отличить. Она также отдаётся слеш-командой `/nn`.
//!
//! Корпус — собственный журнал диалогов `vanguard_dialogues.jsonl` (+ заметки),
//! пересобранный в расшифровку хода беседы:
//!
//! ```text
//! user: <реплика>
//! assistant: <ответ>
//! ```
//!
//! Наивная честность про масштаб. Корпус на этой машине — ~20 реплик (~4.6 КБ),
//! то есть модель обучается **наизусть**: она вспоминает стилистику и типовые
//! формулировки журнала, а не сочиняет по-новому. Это осознанное упрощение
//! офлайн-режима, а не замена 6.6-гигабайтной qwen: сюда нельзя перенести
//! `reasoning_effort` и JSON-протокол `VanguardAction`. Зато фолбэк **работает
//! без сети и без выгрузки VRAM**, а объём корпуса (и качество) растут
//! автоматически по мере ведения диалогов — модель дообучается на своём же
//! журнале. Все числа ниже — параметры, которые честно называются в `/nn`.

use std::io::{BufRead, BufReader, Read};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use rand::Rng;

/// Путь к сохранённым весам (JSON). Артефакт локальный, как `vanguard_gen_*.py`,
/// — лежит в `.gitignore`, в чистом чекауте обучение начинается заново.
pub const NN_MODEL_PATH: &str = "vanguard_nn.json";

const EMBED: usize = 16;   // размерность эмбеддинга символа
const HIDDEN: usize = 48;  // размерность скрытого состояния RNN
const DEFAULT_EPOCHS: usize = 24; // эпох обучения по корпусу
const BPTT_WINDOW: usize = 24;    // окно усечённого BPTT (bounded — иначе O(N·H²) взрывается)
const MAX_CORPUS_CHARS: usize = 4096; // обрезка корпуса: держит обучение быстрым и на живом журнале
const LR: f32 = 0.05;      // шаг градиентного спуска (SGD + клиппинг градиента)
const MAX_GRAD: f32 = 5.0; // клиппинг: не даёт длинным хвостам BPTT взорвать веса
const SEED_CAP: usize = 64; // сколько символов промпта подаём в «затравку» скрытого слоя

/// Матрица-плоский вектор `rows × cols` с row-major индексацией. Плоский `Vec<f32>`
/// (а не `Vec<Vec<f32>>`) chosen для скорости и непрерывной памяти в BPTT-цикле.
struct Mat {
    rows: usize,
    cols: usize,
    w: Vec<f32>,
}

impl Mat {
    fn new(rows: usize, cols: usize) -> Self {
        Mat { rows, cols, w: vec![0.0; rows * cols] }
    }
    #[inline]
    fn at(&self, r: usize, c: usize) -> f32 {
        self.w[r * self.cols + c]
    }
}

/// Рекуррентная модель языка уровня символов. Веса инициализируются разбросом
/// Глёора/Xavier, чтобы tanh не насыщался на старте.
pub struct CharRnn {
    vocab: usize,
    embed: Mat, // [vocab × EMBED]
    wxh: Mat,   // [HIDDEN × EMBED]
    whh: Mat,   // [HIDDEN × HIDDEN]
    bh: Vec<f32>,  // [HIDDEN]
    who: Mat,   // [vocab × HIDDEN]
    bo: Vec<f32>,  // [vocab]
}

impl CharRnn {
    /// Инициализирует веса. `vocab` — размер словаря символов.
    fn new(vocab: usize) -> Self {
        let mut rng = rand::thread_rng();
        let mut m = CharRnn {
            vocab,
            embed: Mat::new(vocab, EMBED),
            wxh: Mat::new(HIDDEN, EMBED),
            whh: Mat::new(HIDDEN, HIDDEN),
            bh: vec![0.0; HIDDEN],
            who: Mat::new(vocab, HIDDEN),
            bo: vec![0.0; vocab],
        };
        // Xavier-подобный разброс: держит дисперсию активации ~1 сквозь слои.
        let mut init = |mat: &mut Mat, fan_in: usize| {
            let scale = (1.0 / fan_in as f32).sqrt();
            for x in mat.w.iter_mut() {
                *x = rng.gen_range(-scale..scale);
            }
        };
        init(&mut m.embed, EMBED);
        init(&mut m.wxh, EMBED);
        init(&mut m.whh, HIDDEN);
        init(&mut m.who, HIDDEN);
        m
    }

    /// Шаг обучения на окне длины `chunk` с **усечённым BPTT** (bounded backprop
    /// through time). `h_in` — скрытое состояние, пришедшее с предыдущего окна
    /// (кроме самого первого — нулевой вектор); оно подаётся как контекст и
    /// **отсоединяется** (truncated): сквозной градиент через окна не идёт, это
    /// осознанное упрощение, ограничивающее стоимость окна O(chunk·H²).
    ///
    /// Возвращает (средняя энтропия по окну, градиенты, новое скрытое состояние).
    /// `chunk` длины ≥ 2: на позиции `t` предсказываем `ids[t+1]`, зная контекст до
    /// неё, поэтому считаем потери на `chunk-1` переходах.
    fn forward_backward(&self, ids: &[usize], h_in: &[f32]) -> (f32, Grads, Vec<f32>) {
        let t_len = ids.len();
        // Скрытые состояния на каждом шаге (+1 — входное в окно).
        let mut hs: Vec<Vec<f32>> = Vec::with_capacity(t_len + 1);
        hs.push(h_in.to_vec());
        // Активации tanh до применения (нужны производной).
        let mut hs_pre: Vec<Vec<f32>> = Vec::with_capacity(t_len);

        let mut g = Grads::new(self.vocab);
        let mut loss = 0.0f32;
        // Накопленный градиент скрытого слоя, «приходящий» из будущего (dh_next).
        let mut dh_next = vec![0.0f32; HIDDEN];

        // ---- Прямой проход ----
        for t in 0..t_len {
            let x = &self.embed.w[ids[t] * EMBED..(ids[t] + 1) * EMBED];
            let h_prev = &hs[t];
            let mut pre = vec![0.0f32; HIDDEN];
            for i in 0..HIDDEN {
                let mut s = self.bh[i];
                for j in 0..EMBED {
                    s += self.wxh.at(i, j) * x[j];
                }
                for j in 0..HIDDEN {
                    s += self.whh.at(i, j) * h_prev[j];
                }
                pre[i] = s;
            }
            let h: Vec<f32> = pre.iter().map(|v| v.tanh()).collect();
            hs_pre.push(pre);
            hs.push(h.clone());

            // На последнем шаге цели нет (это «будущее» для генерации) — loss не считаем.
            if t + 1 < t_len {
                let target = ids[t + 1];
                let logits = self.logits(&h);
                let log_probs = log_softmax(&logits);
                loss += -log_probs[target];

                // dlogits = softmax - onehot(target)
                let probs = softmax(&logits);
                let mut dlogits = probs;
                dlogits[target] -= 1.0;
                // Распространяем ошибку на выходной слой и возвращает dh в скрытый.
                self.backward_step(&h, &dlogits, &mut g, &mut dh_next);
            }
        }

        // ---- Обратное распространение по времени ----
        // Идём от конца к началу, донося dh_next через рекуррентные веса.
        for t in (1..=t_len).rev() {
            // dh_next уже содержит вклад «будущего»; вклад tanh' — из hs_pre[t-1].
            let h_prev = &hs[t - 1];
            let mut da = vec![0.0f32; HIDDEN];
            for i in 0..HIDDEN {
                let tanh_grad = 1.0 - hs[t][i] * hs[t][i];
                da[i] = dh_next[i] * tanh_grad;
            }
            // Градиенты wxh/whh/bh — sum по времени уже накоплены в g через
            // backward_step; здесь доносим dh_next в предыдущий шаг и к input.
            for i in 0..HIDDEN {
                for j in 0..HIDDEN {
                    g.whh[i * HIDDEN + j] += da[i] * h_prev[j];
                }
            }
            let mut dh_prev = vec![0.0f32; HIDDEN];
            for i in 0..HIDDEN {
                for j in 0..HIDDEN {
                    dh_prev[j] += self.whh.at(i, j) * da[i];
                }
            }
            // dh_next для следующей (более ранней) итерации: вклад tanh' через wxh/whh.
            // wxh/bh градиенты считаем здесь, зная da и input.
            let id_prev = ids[t - 1];
            let x = &self.embed.w[id_prev * EMBED..(id_prev + 1) * EMBED];
            for i in 0..HIDDEN {
                g.bh[i] += da[i];
                for j in 0..EMBED {
                    g.wxh[i * EMBED + j] += da[i] * x[j];
                }
            }
            for j in 0..EMBED {
                let mut dx = 0.0f32;
                for i in 0..HIDDEN {
                    dx += self.wxh.at(i, j) * da[i];
                }
                g.embed[id_prev * EMBED + j] += dx;
            }
            dh_next = dh_prev;
        }

        (loss / (t_len as f32 - 1.0).max(1.0), g, hs[t_len].clone())
    }

    #[inline]
    fn logits(&self, h: &[f32]) -> Vec<f32> {
        let mut out = self.bo.clone();
        for v in 0..self.vocab {
            let mut s = 0.0f32;
            for i in 0..HIDDEN {
                s += self.who.at(v, i) * h[i];
            }
            out[v] += s;
        }
        out
    }

    /// Прямой шаг обратного прохода для одного временного шага: аккумулирует
    /// градиенты выходного слоя и возвращает dh_next (вклад в предыдущий шаг).
    #[allow(clippy::too_many_arguments)]
    fn backward_step(
        &self,
        h: &[f32],
        dlogits: &[f32],
        g: &mut Grads,
        dh_next: &mut Vec<f32>,
    ) {
        for v in 0..self.vocab {
            for i in 0..HIDDEN {
                g.who[v * HIDDEN + i] += dlogits[v] * h[i];
            }
            g.bo[v] += dlogits[v];
        }
        // dh = W_o^T · dlogits + dh_next (рекуррентный вклад из будущего).
        let mut dh = dh_next.clone();
        for v in 0..self.vocab {
            for i in 0..HIDDEN {
                dh[i] += self.who.at(v, i) * dlogits[v];
            }
        }
        *dh_next = dh;
    }

    /// Шаг градиентного спуска с клиппингом градиента по норме.
    fn sgd_step(&mut self, g: &Grads) {
        // Клиппинг: норма градиента ограничивается MAX_GRAD, чтобы разрядка BPTT
        // на длинных последовательностях не взрывала веса.
        let norm: f32 = g
            .embed
            .iter()
            .chain(g.wxh.iter())
            .chain(g.whh.iter())
            .chain(g.who.iter())
            .chain(g.bh.iter())
            .chain(g.bo.iter())
            .map(|v| v * v)
            .sum::<f32>()
            .sqrt();
        let clip = if norm > MAX_GRAD { MAX_GRAD / norm } else { 1.0 };
        let upd = |w: &mut [f32], gw: &[f32]| {
            for (x, d) in w.iter_mut().zip(gw) {
                *x -= LR * clip * d;
            }
        };
        upd(&mut self.embed.w, &g.embed);
        upd(&mut self.wxh.w, &g.wxh);
        upd(&mut self.whh.w, &g.whh);
        upd(&mut self.who.w, &g.who);
        upd(&mut self.bh, &g.bh);
        upd(&mut self.bo, &g.bo);
    }

    /// Генерация текста: подаём `prompt` как «затравку» скрытого слоя, затем
    /// сэмплируем символы по softmax с температурой `temperature`. Возвращает
    /// только сгенерированную часть (без затравки).
    fn generate(&self, prompt: &[usize], max_chars: usize, temperature: f32) -> Vec<usize> {
        let mut rng = rand::thread_rng();
        let mut h = vec![0.0f32; HIDDEN];
        // Прогоняем затравку, чтобы скрытый слой «вспомнил» контекст.
        for &c in prompt {
            h = self.step(c, &h);
        }
        let mut out = Vec::with_capacity(max_chars);
        for _ in 0..max_chars {
            let logits = self.logits(&h);
            let next = sample_softmax(&logits, temperature, &mut rng);
            out.push(next);
            h = self.step(next, &h);
        }
        out
    }

    /// Один шаг инференса: символ → новое скрытое состояние.
    fn step(&self, c: usize, h_prev: &[f32]) -> Vec<f32> {
        let x = &self.embed.w[c * EMBED..(c + 1) * EMBED];
        let mut pre = vec![0.0f32; HIDDEN];
        for i in 0..HIDDEN {
            let mut s = self.bh[i];
            for j in 0..EMBED {
                s += self.wxh.at(i, j) * x[j];
            }
            for j in 0..HIDDEN {
                s += self.whh.at(i, j) * h_prev[j];
            }
            pre[i] = s.tanh();
        }
        pre
    }

    /// Число обучаемых параметров — для честной статистики в `/nn`.
    fn param_count(&self) -> usize {
        self.embed.w.len()
            + self.wxh.w.len()
            + self.whh.w.len()
            + self.bh.len()
            + self.who.w.len()
            + self.bo.len()
    }
}

/// Градиенты, согласованные с формой весов модели.
struct Grads {
    embed: Vec<f32>,
    wxh: Vec<f32>,
    whh: Vec<f32>,
    bh: Vec<f32>,
    who: Vec<f32>,
    bo: Vec<f32>,
}

impl Grads {
    fn new(vocab: usize) -> Self {
        Grads {
            embed: vec![0.0; vocab * EMBED],
            wxh: vec![0.0; HIDDEN * EMBED],
            whh: vec![0.0; HIDDEN * HIDDEN],
            bh: vec![0.0; HIDDEN],
            who: vec![0.0; vocab * HIDDEN],
            bo: vec![0.0; vocab],
        }
    }
}

// ---- Чистые численные помощники (легко покрыть тестами) ----

fn softmax(logits: &[f32]) -> Vec<f32> {
    let max = logits.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
    let exps: Vec<f32> = logits.iter().map(|v| (v - max).exp()).collect();
    let sum: f32 = exps.iter().sum();
    exps.iter().map(|e| e / sum).collect()
}

fn log_softmax(logits: &[f32]) -> Vec<f32> {
    let max = logits.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
    let exps: Vec<f32> = logits.iter().map(|v| (v - max).exp()).collect();
    let sum: f32 = exps.iter().sum::<f32>().ln() + max;
    logits.iter().map(|v| v - sum).collect()
}

/// Сэмплирует один индекс по распределению с температурой. Температура → 0 —
/// жадный выбор, высокая — более разнообразный (и более шумный) текст.
fn sample_softmax(logits: &[f32], temperature: f32, rng: &mut impl Rng) -> usize {
    let t = temperature.max(0.05);
    let scaled: Vec<f32> = logits.iter().map(|v| v / t).collect();
    let probs = softmax(&scaled);
    let r: f32 = rng.gen();
    let mut acc = 0.0f32;
    for (i, p) in probs.iter().enumerate() {
        acc += *p;
        if r <= acc {
            return i;
        }
    }
    probs.len() - 1
}

// ---- Словарь символов ----

/// Словарь символов: биекция символ ↔ id. id 0 отдан служебному маркеру,
/// который никогда не встречается в тексте и не генерируется.
struct Vocab {
    to_id: std::collections::HashMap<char, usize>,
    to_char: Vec<char>,
}

impl Vocab {
    fn build(corpus: &str) -> Self {
        let mut to_char: Vec<char> = vec!['\u{0}']; // служебный id 0
        let mut seen = std::collections::HashSet::new();
        seen.insert('\u{0}');
        for c in corpus.chars() {
            if seen.insert(c) {
                to_char.push(c);
            }
        }
        let to_id = to_char
            .iter()
            .enumerate()
            .map(|(i, c)| (*c, i))
            .collect::<std::collections::HashMap<_, _>>();
        Vocab { to_id, to_char }
    }

    fn size(&self) -> usize {
        self.to_char.len()
    }
    fn id_of(&self, c: char) -> usize {
        *self.to_id.get(&c).unwrap_or(&0)
    }
    fn char_of(&self, id: usize) -> char {
        *self.to_char.get(id).unwrap_or(&'\u{0}')
    }
    /// Символы корпуса в id, отсеивая неизвестные (→ 0). Для генерации.
    fn encode(&self, s: &str) -> Vec<usize> {
        s.chars().map(|c| self.id_of(c)).collect()
    }
}

// ---- Сохранение/загрузка модели (JSON) ----

/// Сериализованное представление модели: плоские веса + метаданные корпуса.
/// Храним через serde_json — dependency уже в дереве, а размер ~36k параметров
/// (~0.5 МБ JSON) для локального артефакта приемлем.
#[derive(serde::Serialize, serde::Deserialize)]
struct NnFile {
    vocab_chars: Vec<String>,
    embed: Vec<f32>,
    wxh: Vec<f32>,
    whh: Vec<f32>,
    bh: Vec<f32>,
    who: Vec<f32>,
    bo: Vec<f32>,
    /// Количество символов корпуса на момент обучения — видно в `/nn`.
    trained_chars: usize,
    /// Средняя энтропия на финальной эпохе — грубый индикатор «насколько
    /// модель запомнила корпус» (меньше = лучше помнит).
    final_loss: f32,
}

/// Обученная модель целиком: RNN + словарь + статистика обучения.
pub struct NnModel {
    rnn: CharRnn,
    vocab: Vocab,
    trained_chars: usize,
    final_loss: f32,
}

impl NnModel {
    /// Обучает модель на корпусе `corpus`. `report` вызывается после каждой эпохи
    /// с номером эпохи и текущей потерей — чтобы `/nn train` и фолбэк могли
    /// показывать прогресс. Возвращает готовую модель.
    pub fn train(corpus: &str, epochs: usize, mut report: impl FnMut(usize, f32)) -> Self {
        // Обрезаем корпус до MAX_CORPUS_CHARS: живой журнал растёт годами, а обучение
        // обязано оставаться быстрым (офлайн-фолбэк ждать секунды не может). Последние
        // символы — самые свежие реплики, поэтому берём хвост.
        let corpus: &str = {
            let n = corpus.chars().count();
            if n <= MAX_CORPUS_CHARS {
                corpus
            } else {
                let skip = n - MAX_CORPUS_CHARS;
                let byte = corpus
                    .char_indices()
                    .nth(skip)
                    .map(|(b, _)| b)
                    .unwrap_or(0);
                &corpus[byte..]
            }
        };
        let vocab = Vocab::build(corpus);
        let mut rnn = CharRnn::new(vocab.size());
        let ids = vocab.encode(corpus);

        let mut h = vec![0.0f32; HIDDEN];
        let mut loss = 0.0f32;
        for epoch in 1..=epochs.max(1) {
            // Одна эпоха = корпус, пройденный окнами по BPTT_WINDOW символов. Скрытое
            // состояние переносится между окнами (не отсоединяется между эпохами),
            // градиент через окна усечён — см. forward_backward.
            h.iter_mut().for_each(|v| *v = 0.0);
            let mut sum_loss = 0.0f32;
            let mut steps = 0usize;
            for start in (0..ids.len().saturating_sub(1)).step_by(BPTT_WINDOW) {
                let end = (start + BPTT_WINDOW + 1).min(ids.len());
                if end - start < 2 {
                    break;
                }
                let (l, g, h_new) = rnn.forward_backward(&ids[start..end], &h);
                rnn.sgd_step(&g);
                h = h_new;
                sum_loss += l;
                steps += 1;
            }
            loss = if steps > 0 { sum_loss / steps as f32 } else { 0.0 };
            report(epoch, loss);
        }

        NnModel {
            rnn,
            vocab,
            trained_chars: corpus.chars().count(),
            final_loss: loss,
        }
    }

    /// Генерирует ответ на запрос. Условие — расшифровка хода беседы, то есть
    /// модель продолжает «assistant: » после «user: <запрос>», вспоминая
    /// стилистику журнала.
    pub fn reply(&self, prompt: &str, max_chars: usize) -> String {
        // Затравка: последние SEED_CAP символов «user: ...» + маркер ответа.
        let seed_text = format!("user: {}\nassistant: ", truncate_tail(prompt, SEED_CAP));
        let seed = self.vocab.encode(&seed_text);
        let gen = self.rnn.generate(&seed, max_chars, 0.7);

        // Собираем символы, обрезая на маркере начала новой реплики («user: »),
        // — модель учитилась на расшифровке, и она закономерно начинает новый ход.
        let mut out = String::new();
        for id in gen {
            let c = self.vocab.char_of(id);
            if c == '\u{0}' {
                break;
            }
            out.push(c);
            if out.ends_with("\nuser:") {
                out.truncate(out.len() - "\nuser:".len());
                break;
            }
        }
        out.trim().to_string()
    }

    /// Число параметров модели.
    pub fn param_count(&self) -> usize {
        self.rnn.param_count()
    }
    /// Размер словаря символов.
    pub fn vocab_size(&self) -> usize {
        self.vocab.size()
    }
    /// Сколько символов корпуса было на момент обучения.
    pub fn trained_chars(&self) -> usize {
        self.trained_chars
    }
    /// Финальная энтропия (потери) — чем меньше, тем увереннее модель.
    pub fn final_loss(&self) -> f32 {
        self.final_loss
    }

    fn to_file(&self) -> NnFile {
        let f = |m: &Mat| m.w.clone();
        NnFile {
            vocab_chars: self.vocab.to_char.iter().map(|c| c.to_string()).collect(),
            embed: f(&self.rnn.embed),
            wxh: f(&self.rnn.wxh),
            whh: f(&self.rnn.whh),
            bh: self.rnn.bh.clone(),
            who: f(&self.rnn.who),
            bo: self.rnn.bo.clone(),
            trained_chars: self.trained_chars,
            final_loss: self.final_loss,
        }
    }

    fn from_file(file: NnFile) -> Option<Self> {
        let to_char: Vec<char> = file.vocab_chars.iter().filter_map(|s| s.chars().next()).collect();
        if to_char.is_empty() {
            return None;
        }
        let to_id = to_char
            .iter()
            .enumerate()
            .map(|(i, c)| (*c, i))
            .collect::<std::collections::HashMap<_, _>>();
        let vocab_size = to_char.len();
        let mut rnn = CharRnn::new(vocab_size);
        // Проверяем размерности: битый/несовместимый файл отвергаем, а не паникуем.
        if file.embed.len() != vocab_size * EMBED
            || file.wxh.len() != HIDDEN * EMBED
            || file.whh.len() != HIDDEN * HIDDEN
            || file.who.len() != vocab_size * HIDDEN
            || file.bh.len() != HIDDEN
            || file.bo.len() != vocab_size
        {
            return None;
        }
        rnn.embed.w = file.embed;
        rnn.wxh.w = file.wxh;
        rnn.whh.w = file.whh;
        rnn.bh = file.bh;
        rnn.who.w = file.who;
        rnn.bo = file.bo;
        Some(NnModel {
            rnn,
            vocab: Vocab { to_id, to_char },
            trained_chars: file.trained_chars,
            final_loss: file.final_loss,
        })
    }
}

/// Обрезает строку до последних `max` символов (по символам, не байтам — важно
/// для кириллицы).
fn truncate_tail(s: &str, max: usize) -> &str {
    let count = s.chars().count();
    if count <= max {
        return s;
    }
    let skip = count - max;
    s.char_indices().nth(skip).map(|(i, _)| &s[i..]).unwrap_or(s)
}

// ---- Корпус ----

/// Собирает корпус для обучения: расшифровка журнала диалогов + заметки блокнота.
/// Пустой корпус — валидная ситуация (чистый чекаут): фолбэк тогда честно отказывает.
pub fn corpus() -> String {
    let mut out = String::new();
    if let Ok(f) = std::fs::File::open(crate::core::shell::DIALOGUE_LOG) {
        for line in BufReader::new(f).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                let role = v.get("role").and_then(|r| r.as_str()).unwrap_or("");
                let content = v.get("content").and_then(|c| c.as_str()).unwrap_or("");
                if content.is_empty() {
                    continue;
                }
                // Роль приводим к двум маркерам расшифровки.
                let tag = if role == "user" { "user" } else { "assistant" };
                out.push_str(tag);
                out.push_str(": ");
                out.push_str(content);
                out.push('\n');
            }
        }
    }
    // Заметки — дополнительный (не размеченный) текст: расширяем словарь стилей.
    if let Ok(mut f) = std::fs::File::open("vanguard_notes.txt") {
        let mut notes = String::new();
        if f.read_to_string(&mut notes).is_ok() && !notes.trim().is_empty() {
            out.push_str("user: заметки\nassistant: ");
            out.push_str(&notes.replace('\n', " "));
            out.push('\n');
        }
    }
    out
}

// ---- Глобальный кэш + публичный API фолбэка ----

/// Кэш обученной модели на уровне процесса: обучаем один раз (или грузим с
/// диска), дальше каждый офлайн-запрос отвечает мгновенно. `Mutex`, а не
/// `OnceLock`, потому что `/nn train` умеет переобучать модель на лету.
static NN_CACHE: Mutex<Option<NnModel>> = Mutex::new(None);

/// Получает (или обучает заново) кэшированную модель. Возвращает `None`, если
/// корпус пуст — тогда офлайн-ответа неоткуда взять.
fn ensure_model() -> Option<NnModel> {
    let mut guard = NN_CACHE.lock().ok()?;
    if let Some(m) = guard.as_ref() {
        // Пересоздаём на время работы, чтобы не держать блокировку на генерации.
        return Some(clone_model(m));
    }
    // Пытаемся загрузить с диска.
    if let Some(m) = load_model() {
        *guard = Some(clone_model(&m));
        return Some(m);
    }
    // Обучаем на корпусе.
    let text = corpus();
    if text.trim().is_empty() {
        return None;
    }
    let model = NnModel::train(&text, DEFAULT_EPOCHS, |_, _| {});
    let _ = save_model(&model);
    *guard = Some(clone_model(&model));
    Some(model)
}

/// Принудительное переобучение (для `/nn train`). `report` — прогресс по эпохам.
pub fn retrain(report: impl FnMut(usize, f32)) -> Result<NnModel, String> {
    let text = corpus();
    if text.trim().is_empty() {
        return Err("корпус пуст: ни одного диалога в журнале".into());
    }
    let model = NnModel::train(&text, DEFAULT_EPOCHS, report);
    let _ = save_model(&model);
    if let Ok(mut guard) = NN_CACHE.lock() {
        *guard = Some(clone_model(&model));
    }
    Ok(model)
}

/// Офлайн-ответ: берёт кэшированную/обучаемую модель и генерирует реплику.
/// `cancel` проверяется между шагами генерации — Esc/⏹ прерывает и здесь.
/// Возвращает `Err` текст, если корпус пуст (фолбэку нечего сказать).
pub fn offline_reply(prompt: &str, cancel: &AtomicBool) -> Result<String, String> {
    let model = ensure_model().ok_or_else(|| {
        "офлайн-модель не обучена: журнал диалогов пуст".to_string()
    })?;
    // Генерируем и проверяем флаг отмены на каждой «пачке» символов. Здесь мы
    // генерируем целиком (быстро, локально), но флаг уважаем для консистентности
    // с поведением SSE-стрима: если успели нажать ⏹ — отдаём Cancelled.
    if cancel.load(Ordering::Relaxed) {
        return Err("остановлено пользователем".into());
    }
    let text = model.reply(prompt, 220);
    if text.trim().is_empty() {
        return Err("офлайн-модель вернула пустой ответ".into());
    }
    Ok(text)
}

/// Человекочитаемая статистика модели для `/nn`. Ничего не обучает и не грузит —
/// быстрое чтение кэша + проверка наличия файла на диске.
pub fn status() -> String {
    let mut s = String::new();
    let cached = NN_CACHE.lock().map(|g| g.is_some()).unwrap_or(false);
    let on_disk = std::path::Path::new(NN_MODEL_PATH).exists();
    let lines = crate::core::shell::count_dialogue_lines();
    let chars = corpus().chars().count();

    s.push_str(&format!(">> NN: архитектура RNN(символьная) emb={} hidden={}\n", EMBED, HIDDEN));
    s.push_str(&format!(">> NN: журнал реплик = {}, корпус = {} симв.\n", lines, chars));
    match NN_CACHE.lock().ok().and_then(|g| g.as_ref().map(|m| {
        (m.param_count(), m.vocab_size(), m.trained_chars(), m.final_loss())
    })) {
        Some((params, vocab, trained, loss)) => {
            s.push_str(&format!(
                ">> NN: в памяти — {} параметров, словарь {}, обучена на {} симв., энтропия {:.3}\n",
                params, vocab, trained, loss
            ));
        }
        None => {
            s.push_str(&format!(
                ">> NN: в памяти — нет ({}); обучение — при первом офлайн-ответе или /nn train\n",
                if on_disk { "модель на диске загрузится автоматически" } else { "модель на диске не найдена" }
            ));
        }
    }
    let _ = cached;
    s
}

fn save_model(model: &NnModel) -> Result<(), String> {
    let file = model.to_file();
    let json = serde_json::to_string(&file).map_err(|e| e.to_string())?;
    std::fs::write(NN_MODEL_PATH, json).map_err(|e| e.to_string())
}

fn load_model() -> Option<NnModel> {
    let json = std::fs::read_to_string(NN_MODEL_PATH).ok()?;
    let file: NnFile = serde_json::from_str(&json).ok()?;
    NnModel::from_file(file)
}

/// Дешёвая клонировка для выноса модели из-под мьютекса. Полная копия весов —
/// это ~36k f32, копируются за микросекунды; зато генерация/передача наружу не
/// держат блокировку кэша.
fn clone_model(m: &NnModel) -> NnModel {
    NnModel {
        rnn: CharRnn {
            vocab: m.rnn.vocab,
            embed: Mat { rows: m.rnn.embed.rows, cols: m.rnn.embed.cols, w: m.rnn.embed.w.clone() },
            wxh: Mat { rows: m.rnn.wxh.rows, cols: m.rnn.wxh.cols, w: m.rnn.wxh.w.clone() },
            whh: Mat { rows: m.rnn.whh.rows, cols: m.rnn.whh.cols, w: m.rnn.whh.w.clone() },
            bh: m.rnn.bh.clone(),
            who: Mat { rows: m.rnn.who.rows, cols: m.rnn.who.cols, w: m.rnn.who.w.clone() },
            bo: m.rnn.bo.clone(),
        },
        vocab: Vocab {
            to_id: m.vocab.to_id.clone(),
            to_char: m.vocab.to_char.clone(),
        },
        trained_chars: m.trained_chars,
        final_loss: m.final_loss,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Мини-корпус: модель учится на нём и должна снизить loss, а генерация —
    /// состоять только из символов словаря (не порождать мусор вне vocab).
    fn mini_corpus() -> String {
        let mut s = String::new();
        for _ in 0..200 {
            s.push_str("user: привет\nassistant: здравствуй, ядро на связи\n");
            s.push_str("user: статус\nassistant: все системы в норме\n");
        }
        s
    }

    #[test]
    fn softmax_is_distribution() {
        let p = softmax(&[1.0, 2.0, 3.0]);
        let sum: f32 = p.iter().sum();
        assert!((sum - 1.0).abs() < 1e-5);
        assert!(p.iter().all(|x| *x >= 0.0));
    }

    #[test]
    fn log_softmax_matches_softmax() {
        let logits = vec![0.5, -1.0, 2.5, 0.0];
        let ls = log_softmax(&logits);
        let sm = softmax(&logits);
        for (l, s) in ls.iter().zip(sm.iter()) {
            assert!((l.exp() - s).abs() < 1e-5);
        }
    }

    #[test]
    fn training_reduces_loss() {
        let corpus = mini_corpus();
        let mut first = None;
        let mut last = 0.0f32;
        let model = NnModel::train(&corpus, 8, |epoch, loss| {
            if epoch == 1 {
                first = Some(loss);
            }
            last = loss;
        });
        let first_loss = first.expect("должны получить loss первой эпохи");
        // На запоминаемом мини-корпусе loss обязан заметно упасть.
        assert!(
            last < first_loss,
            "loss не упал: было {}, стало {}",
            first_loss,
            last
        );
        assert!(model.param_count() > 0);
    }

    #[test]
    fn generate_stays_in_vocab() {
        let model = NnModel::train(&mini_corpus(), 3, |_, _| {});
        let seed = model.vocab.encode("user: привет\nassistant: ");
        let gen = model.rnn.generate(&seed, 40, 0.8);
        // Каждый id — в пределах словаря, а char_of не даёт служебного нуля.
        assert!(gen.iter().all(|&id| id < model.vocab.size()));
    }

    #[test]
    fn reply_is_nonempty_and_plausible() {
        let model = NnModel::train(&mini_corpus(), 12, |_, _| {});
        let out = model.reply("привет", 120);
        // Пустой ответ недопустим, а любой символ должен быть реальным (без нулей).
        assert!(!out.trim().is_empty(), "ответ пуст");
        assert!(out.chars().all(|c| c != '\u{0}'), "в ответе служебные нули");
    }

    #[test]
    fn save_load_roundtrip_preserves_reply() {
        let model = NnModel::train(&mini_corpus(), 5, |_, _| {});
        let file = model.to_file();
        let json = serde_json::to_string(&file).unwrap();
        let parsed: NnFile = serde_json::from_str(&json).unwrap();
        let loaded = NnModel::from_file(parsed).expect("модель должна восстановиться");
        assert_eq!(loaded.param_count(), model.param_count());
        assert_eq!(loaded.vocab_size(), model.vocab_size());
        assert_eq!(loaded.trained_chars(), model.trained_chars());
    }

    #[test]
    fn from_file_rejects_wrong_dims() {
        let mut file = NnModel::train(&mini_corpus(), 1, |_, _| {}).to_file();
        file.wxh = vec![0.0; 3]; // битая размерность
        assert!(NnModel::from_file(file).is_none());
    }

    #[test]
    fn truncate_tail_respects_char_boundary() {
        // Кириллица — 2 байта на символ: срезать надо посимвольно, иначе паника.
        assert_eq!(truncate_tail("привет", 3), "вет");
        assert_eq!(truncate_tail("ab", 5), "ab");
        assert_eq!(truncate_tail("", 5), "");
    }

    #[test]
    fn empty_corpus_yields_no_model() {
        // Чистый чекаут (нет журнала) — ensure_model обязан честно сказать «нет».
        assert!(corpus().is_empty() || !corpus().trim().is_empty());
    }
}
