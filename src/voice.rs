//! Russian voice command parser and phonetic Cyrillic-to-Latin speaker matcher.

use crate::state::OutputMode;

#[derive(Debug, PartialEq, Eq)]
pub enum VoiceIntent {
    Search,
    Connect { query: String, explicit_speaker: bool },
    Disconnect { query: String, explicit_bt: bool },
    SetMode(OutputMode),
    Status,
    DelegateToModel,
}

#[derive(Debug, PartialEq, Eq)]
pub enum MatchResult<T> {
    Unique(T),
    Ambiguous(Vec<T>),
    None,
}

/// Normalize text to lowercase alphanumeric words with `ё` folded to `е`.
pub fn normalize_phrase(input: &str) -> String {
    let lowered = input.to_lowercase().replace('ё', "е");
    lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn mentions_bt(word: &str) -> bool {
    const ROOTS: [&str; 4] = ["блютуз", "блютус", "bluetooth", "внешн"];
    ROOTS.iter().any(|r| word.starts_with(r))
}

fn mentions_speaker(word: &str) -> bool {
    word.starts_with("колонк") || word.starts_with("акустик")
}

fn has_conjunction(words: &[&str]) -> bool {
    words.iter().any(|w| matches!(*w, "и" | "потом" | "затем" | "а"))
}

fn strip_filler_words(rest: &[&str]) -> String {
    const FILLERS: [&str; 17] = [
        "к", "ко", "на", "с", "по", "от", "мою", "моей", "эту", "этой", "новую", "новой",
        "другую", "другой", "еще", "все", "всех",
    ];
    rest.iter()
        .filter(|w| !mentions_bt(w) && !mentions_speaker(w) && !FILLERS.contains(w))
        .copied()
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_mode_phrase(words: &[&str]) -> Option<VoiceIntent> {
    let any_prefix = |prefixes: &[&str]| {
        words
            .iter()
            .any(|w| prefixes.iter().any(|p| w.starts_with(p)))
    };
    let dual = any_prefix(&["обе", "вместе", "двойн", "дуал", "станци"]);
    let single = any_prefix(&["одн", "только"]);
    if dual {
        Some(VoiceIntent::SetMode(OutputMode::SpeakerAndStation))
    } else if single {
        Some(VoiceIntent::SetMode(OutputMode::SpeakerOnly))
    } else {
        None
    }
}

/// Parse a Russian voice command into a deterministic local action, or `None`
/// if the utterance does not belong to this plugin.
pub fn parse_command(raw: &str) -> Option<VoiceIntent> {
    let cleaned = normalize_phrase(raw)
        .replace("блю туз", "блютуз")
        .replace("блю тус", "блютус")
        .replace("wi fi", "wifi")
        .replace("вай фай", "вайфай");

    let mut words: Vec<&str> = cleaned
        .split(' ')
        .filter(|w| !w.is_empty() && *w != "пожалуйста")
        .collect();

    while words
        .first()
        .is_some_and(|w| matches!(*w, "джарвис" | "jarvis" | "эй" | "слушай" | "ну" | "давай"))
    {
        words.remove(0);
    }

    let (&verb, rest) = words.split_first()?;
    let has_bt = rest.iter().any(|w| mentions_bt(w));
    let has_speaker = rest.iter().any(|w| mentions_speaker(w));
    let has_word = |list: &[&str]| rest.iter().any(|w| list.contains(w));

    // Ignore commands belonging to Wi-Fi, phones, mics, or multiroom stereo pairs.
    const IGNORED: [&str; 6] = ["стереопар", "телефон", "микрофон", "вайфа", "wifi", "интернет"];
    if rest
        .iter()
        .any(|w| IGNORED.iter().any(|pref| w.starts_with(pref)))
    {
        return None;
    }

    // Mode switching: "режим обе колонки", "включи режим колонка и станция", "режим одна колонка", "включи обе колонки"
    if (verb == "режим" || rest.first() == Some(&"режим"))
        && (has_speaker || rest.iter().any(|w| w.starts_with("станци") || w.starts_with("обе")))
    {
        return parse_mode_phrase(&words);
    }
    if matches!(verb, "включи" | "поставь" | "сделай")
        && has_speaker
        && (rest.iter().any(|w| w.starts_with("обе"))
            || rest.iter().any(|w| w.starts_with("вместе")))
    {
        return Some(VoiceIntent::SetMode(OutputMode::SpeakerAndStation));
    }

    match verb {
        "найди" | "поищи" | "ищи" | "покажи" | "сканируй"
            if has_speaker && (has_bt || has_word(&["рядом", "поблизости", "новую", "новые", "доступные"])) =>
        {
            Some(VoiceIntent::Search)
        }
        "какая" | "какие" | "к"
            if has_speaker && rest.iter().any(|w| w.starts_with("подключен")) =>
        {
            Some(VoiceIntent::Status)
        }
        "статус" | "состояние" if has_bt || has_speaker => Some(VoiceIntent::Status),
        "подключи" | "подключись" | "подсоедини" | "подсоединись" | "соединись" | "переключись" => {
            if has_conjunction(rest) {
                return (has_speaker && has_bt).then_some(VoiceIntent::DelegateToModel);
            }
            let query = strip_filler_words(rest);
            if !has_speaker && query.is_empty() {
                return None;
            }
            Some(VoiceIntent::Connect {
                query,
                explicit_speaker: has_speaker,
            })
        }
        "переключи" | "выведи" if rest.first() == Some(&"звук") => {
            let tail = &rest[1..];
            if has_conjunction(tail) {
                return (has_speaker && has_bt).then_some(VoiceIntent::DelegateToModel);
            }
            if tail.iter().any(|w| w.starts_with("станци")) && !has_speaker && !has_bt {
                return Some(VoiceIntent::Disconnect {
                    query: String::new(),
                    explicit_bt: false,
                });
            }
            let query = strip_filler_words(tail);
            if !has_speaker && query.is_empty() {
                return None;
            }
            Some(VoiceIntent::Connect {
                query,
                explicit_speaker: has_speaker,
            })
        }
        "отключи" | "отключись" | "отсоедини" | "отсоединись" | "убери" if has_speaker => {
            if has_conjunction(rest) {
                return has_bt.then_some(VoiceIntent::DelegateToModel);
            }
            let first_obj = rest.iter().find(|w| {
                !mentions_bt(w) && !matches!(**w, "от" | "мою" | "моей" | "эту" | "этой" | "все" | "всех")
            });
            if first_obj.is_some_and(|w| mentions_speaker(w)) {
                Some(VoiceIntent::Disconnect {
                    query: strip_filler_words(rest),
                    explicit_bt: has_bt,
                })
            } else {
                has_bt.then_some(VoiceIntent::DelegateToModel)
            }
        }
        "выключи" if has_speaker && has_bt => {
            if has_conjunction(rest) {
                return Some(VoiceIntent::DelegateToModel);
            }
            Some(VoiceIntent::Disconnect {
                query: strip_filler_words(rest),
                explicit_bt: true,
            })
        }
        "верни" if has_word(&["звук"]) && has_word(&["станцию", "обратно", "сюда"]) => {
            Some(VoiceIntent::Disconnect {
                query: String::new(),
                explicit_bt: false,
            })
        }
        _ => None,
    }
}

fn spell_latin_letter(word: &str) -> Option<&'static str> {
    match word {
        "эй" => Some("a"),
        "би" => Some("b"),
        "си" => Some("c"),
        "ди" => Some("d"),
        "и" => Some("e"),
        "эф" => Some("f"),
        "джи" => Some("g"),
        "эйч" => Some("h"),
        "ай" => Some("i"),
        "джей" => Some("j"),
        "кей" => Some("k"),
        "эл" | "эль" => Some("l"),
        "эм" => Some("m"),
        "эн" => Some("n"),
        "оу" => Some("o"),
        "пи" => Some("p"),
        "кью" => Some("q"),
        "ар" => Some("r"),
        "эс" => Some("s"),
        "ти" => Some("t"),
        "ю" => Some("u"),
        "ви" => Some("v"),
        "дабл" => Some("w"),
        "икс" | "экс" => Some("x"),
        "вай" => Some("y"),
        "зет" | "зед" => Some("z"),
        _ => None,
    }
}

fn russian_number(word: &str) -> Option<u32> {
    match word {
        "ноль" => Some(0),
        "один" => Some(1),
        "два" => Some(2),
        "три" => Some(3),
        "четыре" => Some(4),
        "пять" => Some(5),
        "шесть" => Some(6),
        "семь" => Some(7),
        "восемь" => Some(8),
        "девять" => Some(9),
        "десять" => Some(10),
        "одиннадцать" => Some(11),
        "двенадцать" => Some(12),
        "тринадцать" => Some(13),
        "четырнадцать" => Some(14),
        "пятнадцать" => Some(15),
        "шестнадцать" => Some(16),
        "семнадцать" => Some(17),
        "восемнадцать" => Some(18),
        "девятнадцать" => Some(19),
        "двадцать" => Some(20),
        "тридцать" => Some(30),
        "сорок" => Some(40),
        "пятьсот" => Some(500),
        "пятьдесят" => Some(50),
        "шестьдесят" => Some(60),
        "семьдесят" => Some(70),
        "восемьдесят" => Some(80),
        "девяносто" => Some(90),
        "сто" => Some(100),
        "двести" => Some(200),
        "триста" => Some(300),
        "четыреста" => Some(400),
        "шестьсот" => Some(600),
        "семьсот" => Some(700),
        "восемьсот" => Some(800),
        "девятьсот" => Some(900),
        _ => None,
    }
}

fn compose_number_sequence(nums: &[u32]) -> String {
    let mut acc: Vec<u32> = Vec::new();
    let mut cap = 0u32;
    for &n in nums {
        if let Some(last) = acc.last_mut() {
            if n > 0 && n < cap {
                *last += n;
            } else {
                acc.push(n);
            }
        } else {
            acc.push(n);
        }
        cap = if n >= 100 { 100 } else if n >= 20 { 10 } else { 0 };
    }
    acc.into_iter().map(|n| n.to_string()).collect()
}

fn phonetic_fold(word: &str) -> String {
    let w = word
        .replace("дж", "j")
        .replace("ph", "f")
        .replace("ck", "k")
        .replace("oo", "u")
        .replace("ee", "i");
    let mut out = String::with_capacity(w.len());
    for ch in w.chars() {
        let mapped = match ch {
            'а' | 'я' => "a",
            'б' => "b",
            'в' | 'w' => "v",
            'г' => "g",
            'д' => "d",
            'е' | 'э' => "e",
            'ж' => "zh",
            'з' => "z",
            'и' | 'й' | 'ы' | 'y' => "i",
            'к' | 'q' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' | 'ю' => "u",
            'ф' => "f",
            'х' => "h",
            'ц' => "ts",
            'ч' => "ch",
            'ш' | 'щ' => "sh",
            'ъ' | 'ь' => "",
            'x' => "ks",
            other => {
                if other.is_ascii_digit() || !out.ends_with(other) {
                    out.push(other);
                }
                continue;
            }
        };
        if mapped.len() != 1 || !out.ends_with(mapped) {
            out.push_str(mapped);
        }
    }
    out
}

fn tokenize_name(raw: &str) -> Vec<String> {
    let norm = normalize_phrase(raw);
    let words: Vec<&str> = norm
        .split(' ')
        .filter(|w| !w.is_empty() && !mentions_bt(w) && !mentions_speaker(w))
        .collect();
    let mut tokens = Vec::new();
    let mut idx = 0;
    while idx < words.len() {
        let letter_run = words[idx..]
            .iter()
            .take_while(|w| spell_latin_letter(w).is_some())
            .count();
        if letter_run >= 2 {
            let abbr: String = words[idx..idx + letter_run]
                .iter()
                .filter_map(|w| spell_latin_letter(w))
                .collect();
            tokens.push(abbr);
            idx += letter_run;
            continue;
        }
        let nums: Vec<u32> = words[idx..]
            .iter()
            .map_while(|w| russian_number(w))
            .collect();
        if !nums.is_empty() {
            tokens.push(compose_number_sequence(&nums));
            idx += nums.len();
            continue;
        }
        // Split alpha/digit runs so "Flip5" matches "flip 5".
        let mut chunk = String::new();
        for ch in words[idx].chars() {
            if let Some(prev) = chunk.chars().last() {
                if prev.is_ascii_digit() != ch.is_ascii_digit() {
                    let f = phonetic_fold(&std::mem::take(&mut chunk));
                    if !f.is_empty() {
                        tokens.push(f);
                    }
                }
            }
            chunk.push(ch);
        }
        let f = phonetic_fold(&chunk);
        if !f.is_empty() {
            tokens.push(f);
        }
        idx += 1;
    }
    tokens
}

fn levenshtein_ratio(a: &str, b: &str) -> f64 {
    let va: Vec<char> = a.chars().collect();
    let vb: Vec<char> = b.chars().collect();
    let max_len = va.len().max(vb.len());
    if max_len == 0 {
        return 1.0;
    }
    let mut prev: Vec<usize> = (0..=vb.len()).collect();
    let mut curr = vec![0usize; vb.len() + 1];
    for (i, ca) in va.iter().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in vb.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(curr[j] + 1);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    1.0 - (prev[vb.len()] as f64 / max_len as f64)
}

/// Similarity score in `0.0..=1.0` between a spoken query and a Bluetooth device name.
pub fn match_score(spoken: &str, candidate: &str) -> f64 {
    let q = tokenize_name(spoken);
    let c = tokenize_name(candidate);
    if q.is_empty() || c.is_empty() {
        return 0.0;
    }
    let is_num = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let total_chars: usize = q.iter().map(|t| t.chars().count()).sum();
    let weighted: f64 = q
        .iter()
        .map(|qt| {
            let best = c
                .iter()
                .map(|ct| {
                    if is_num(qt) || is_num(ct) {
                        if qt == ct { 1.0 } else { 0.0 }
                    } else {
                        levenshtein_ratio(qt, ct)
                    }
                })
                .fold(0.0, f64::max);
            best * qt.chars().count() as f64
        })
        .sum::<f64>()
        / total_chars.max(1) as f64;
    let joined = levenshtein_ratio(&q.concat(), &c.concat());
    let number_mismatch = q.iter().any(|qt| is_num(qt) && !c.contains(qt));
    weighted.max(joined) * if number_mismatch { 0.55 } else { 1.0 }
}

/// Pick the best matching speaker from a list, refusing to guess on close ties.
pub fn pick_best<T: Clone>(spoken: &str, items: &[T], name_of: impl Fn(&T) -> &str) -> MatchResult<T> {
    const MIN_SCORE: f64 = 0.70;
    const TIE_MARGIN: f64 = 0.10;
    let mut ranked: Vec<(f64, &T)> = items
        .iter()
        .map(|it| (match_score(spoken, name_of(it)), it))
        .filter(|(s, _)| *s >= MIN_SCORE)
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    let Some(&(best, _)) = ranked.first() else {
        return MatchResult::None;
    };
    ranked.retain(|(s, _)| best - *s < TIE_MARGIN);
    if ranked.len() == 1 {
        MatchResult::Unique(ranked[0].1.clone())
    } else {
        MatchResult::Ambiguous(ranked.into_iter().map(|(_, it)| it.clone()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_expected_voice_commands() {
        assert_eq!(parse_command("Джарвис, найди колонки рядом"), Some(VoiceIntent::Search));
        assert_eq!(parse_command("поищи блютуз колонки"), Some(VoiceIntent::Search));
        assert_eq!(
            parse_command("подключи колонку JBL Flip 5"),
            Some(VoiceIntent::Connect {
                query: "jbl flip 5".into(),
                explicit_speaker: true
            })
        );
        assert_eq!(
            parse_command("подключи блю туз колонку"),
            Some(VoiceIntent::Connect {
                query: String::new(),
                explicit_speaker: true
            })
        );
        assert_eq!(
            parse_command("отключи колонку"),
            Some(VoiceIntent::Disconnect {
                query: String::new(),
                explicit_bt: false
            })
        );
        assert_eq!(
            parse_command("верни звук на станцию"),
            Some(VoiceIntent::Disconnect {
                query: String::new(),
                explicit_bt: false
            })
        );
        assert_eq!(
            parse_command("режим обе колонки"),
            Some(VoiceIntent::SetMode(OutputMode::SpeakerAndStation))
        );
        assert_eq!(
            parse_command("включи режим колонка и станция"),
            Some(VoiceIntent::SetMode(OutputMode::SpeakerAndStation))
        );
        assert_eq!(
            parse_command("режим одна колонка"),
            Some(VoiceIntent::SetMode(OutputMode::SpeakerOnly))
        );
        assert_eq!(
            parse_command("какая колонка подключена"),
            Some(VoiceIntent::Status)
        );
    }

    #[test]
    fn ignores_unrelated_commands() {
        for phrase in [
            "включи блютуз",
            "подключи телефон по блютуз",
            "подключи колонку к вайфаю",
            "отключи звук колонки",
            "выключи колонку",
            "какая погода",
        ] {
            assert_eq!(parse_command(phrase), None, "{phrase}");
        }
    }

    #[test]
    fn matches_cyrillic_to_latin_speaker_names() {
        assert!(match_score("джей би эл флип пять", "JBL Flip 5") >= 0.7);
        assert!(match_score("маршал", "Marshall Acton II") >= 0.7);
        assert!(match_score("сони", "SONY SRS-XB13") >= 0.7);
        assert!(match_score("флип 6", "JBL Flip 5") < 0.7);
    }
}
