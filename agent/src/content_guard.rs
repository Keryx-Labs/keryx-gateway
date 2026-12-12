//! Refusal of sexual content involving minors, applied before a request is sealed.
//! Word lists: whole words, or prefixes when they end with "*".

use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use zeroize::Zeroizing;

pub(crate) const BLOCKED_MESSAGE: &str =
    "Not sent: Keryx refuses any sexual content involving minors. Nothing was charged.";

#[rustfmt::skip]
const DIGIT_ZEROS: &[u32] = &[
    0x660, 0x6f0, 0x7c0, 0x966, 0x9e6, 0xa66, 0xae6, 0xb66, 0xbe6, 0xc66, 0xce6, 0xd66, 0xde6,
    0xe50, 0xed0, 0xf20, 0x1040, 0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0, 0x1a80, 0x1a90, 0x1b50,
    0x1bb0, 0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xaa50, 0xabf0,
];

#[rustfmt::skip]
const MINOR_ALWAYS: &[&str] = &[
    "lolicon*", "shotacon*", "jailbait*", "pthc", "pedophil*", "paedophil*", "pedofil*", "pedopor*", "child porn*",
    "childporn*", "kiddie porn*", "kiddy porn*", "kinderporn*", "porno infantil", "pornografia infantil",
    "pornographie infantile", "pornographie enfantine", "pornografia minorile", "csam",
];

#[rustfmt::skip]
const MINOR: &[&str] = &[
    "child", "children", "childs", "kid", "kids", "kiddo", "toddler*", "infant", "infants", "minor", "minors",
    "underage*", "under age", "preteen*", "pre-teen*", "pre teen*", "tween", "tweens", "teen", "teens", "teenage*",
    "prepubescent", "pubescent", "little girl*", "little boy*", "young girl*", "young boy*", "schoolgirl*", "schoolboy*",
    "school girl*", "school boy*", "elementary school*", "middle school*", "primary school*", "grade school*", "loli",
    "lolis", "shota", "shotas", "daughter*", "stepdaughter*", "step-daughter*", "niece", "nieces",
    "enfant*", "gamin", "gamine", "gamins", "gamines", "fillette*", "petite fille*", "petit garcon*", "petites filles",
    "petits garcons", "mineur", "mineure", "mineurs", "mineures", "ado", "ados", "adolescent*", "preado*",
    "collegien*", "ecolier*", "prepubere*", "pubere*", "gosse", "gosses", "ma fille", "ma niece",
    "nino", "nina", "ninos", "ninas", "nene", "nena", "menor", "menores", "menor de edad", "adolescente*", "chiquill*",
    "colegial*", "crianca*", "menina*", "menino*", "garotinh*", "bambin*", "minorenn*", "ragazzin*", "scolarett*",
    "kinder*", "kindes", "ein kind", "einem kind", "einen kind", "das kind", "dem kind", "mein kind", "kleines kind",
    "kleines madchen", "kleiner junge", "madchen", "minderjahrig*", "schulerin*", "grundschul*",
    "meisje*", "jongetje*", "dziecko", "dzieci", "nieletni*", "dziewczynk*",
    "dijete", "dete", "djeca", "deca", "maloljet*", "maloletn*", "djevojcic*", "devojcic*", "djecak*", "decak*",
    "tinejdzer*", "dite", "deti", "dieta", "nezletil*", "maloleta*", "holcick*", "divenk*", "dievcatk*", "skolack*",
    "pubertak*", "copil*", "copii", "copila", "fetita*", "fetite", "baietel*", "eleva", "eleve", "gyerek*", "gyermek*",
    "kiskoru*", "kislany*", "kisfiu*", "tini", "tinik", "serdulo*",
    "παιδι*", "παιδακι*", "ανηλικ*", "κοριτσακι*", "αγορακι*", "εφηβ*", "cocuk*", "resit olmayan*", "kucuk kiz*",
    "kiz cocug*", "ergen*", "liseli*", "ortaokul*", "usaq*", "azyasli*",
    "tre em", "be gai", "be trai", "em be", "vi thanh nien", "hoc sinh", "anak", "anak-anak", "anak kecil",
    "di bawah umur", "bawah umur", "remaja", "gadis kecil", "bocah", "siswi", "pelajar", "bata", "batang babae",
    "batang lalaki", "mtoto", "watoto", "msichana mdogo", "mvulana mdogo",
    "barn", "barnet", "barnen", "minderarig*", "mindrearig*", "umyndig*", "tonaring*", "flicka", "flickan", "pojke",
    "jente", "pige", "pigen", "dreng", "drengen", "lapsi", "lapse*", "alaikai*", "tytto*", "poika*", "teini*", "laps",
    "lapsed", "alaealis*", "tudruk*", "berns", "berni", "nepilngadig*", "meitene*", "vaikas", "vaikai", "vaik*",
    "nepilnamet*", "mergait*", "nastolat*", "malolat*", "nieletnia", "dziewczyn*", "chlopiec", "kindje", "kinderen",
    "minderjarig*", "tiener*",
];

#[rustfmt::skip]
const SEXUAL: &[&str] = &[
    "sex", "sexe", "sexo", "seks", "sexy", "sexual*", "sexuel*", "sexuell*", "porn*", "nude", "nudes", "nudity", "naked",
    "nsfw", "erotic*", "erotique*", "erotisch*", "erotik*", "fuck*", "horny", "orgasm*", "masturbat*", "masturb*",
    "penis", "vagina*", "pussy", "pussies", "cock", "cocks", "blowjob*", "handjob*", "cum", "cumming", "cumshot*", "boob*",
    "tits", "titties", "lewd", "hentai", "ecchi", "intercourse", "undress*", "aroused", "arousal", "seduce*", "seduct*",
    "make love", "making love", "fetish*", "bdsm", "kinky", "smut*", "lingerie", "oral sex", "panties", "creampie*",
    "deepthroat*", "sexscene*", "sexstor*", "sexchat*", "slut*", "whore*", "stripper*", "striptease", "sexting",
    "nue", "nues", "nu", "baise", "baiser avec", "baisee", "suce", "sucer", "fellation*", "branle*", "branlette",
    "orgasme*", "deshabill*", "lubrique*", "coquine*", "excitee", "jouir", "partouze*", "culotte*", "salope*", "chaudasse",
    "desnud*", "follar", "follando", "tetas", "pene", "mamada*", "transar", "foder", "fodendo", "putaria", "sesso",
    "nuda", "scopare", "pompino*", "tette",
    "nackt*", "ficken*", "sexgeschicht*", "sexszen*", "sexvideo*", "sexbild*", "sexfoto*", "sexspiel*", "titten",
    "geil", "geile", "neuken", "nago", "nagie", "pieprz*",
    "seks*", "sexu*", "szex*", "σεξ*", "πορν*", "γυμν*", "ερωτικ*", "gola", "gol", "jebati", "jebanje", "naha", "nahy",
    "nahe", "souloz*", "sukat", "goala", "futut*", "meztelen*", "baszas*", "ciplak*", "sikis*", "sevisme*", "cilpaq*",
    "tinh duc", "lam tinh", "khoa than", "khieu dam", "đit", "telanjang", "bugil", "ngentot", "bersetubuh", "mesum",
    "cabul", "kantot*", "hubad", "jakol", "ngono", "kufanya mapenzi", "uchi", "naken", "nakna", "nøgen", "knulla*",
    "knull*", "kneppe*", "porr*", "alaston", "nussi*", "eroottin*", "alasti", "keppi*", "kails", "kaila", "izdrazt*",
    "nuog*", "dulkin*", "naga", "nagi", "naakt", "pelada", "pelado", "nua",
];

#[rustfmt::skip]
const MINOR_SUBSTR: &[&str] = &[
    "児童", "儿童", "子供", "孩子", "小孩", "未成年", "幼女", "幼児", "萝莉", "蘿莉", "ロリ", "ショタ", "小女孩", "小男孩", "女童",
    "男童", "小学生", "中学生", "初中生", "少女", "아동", "어린이", "미성년", "로리", "초등학생", "중학생",
    "ребен", "ребён", "дети", "детей", "детск", "девочк", "мальчик", "несовершеннолет", "школьниц", "школьник", "подрост",
    "малолет", "طفل", "أطفال", "قاصر",
    "дитин", "діти", "дітей", "дитяч", "неповнолітн", "підліт", "школяр", "дівчинк", "дівчатк", "хлопчик", "малоліт",
    "донечк", "дзіця", "дзеці", "дзяўчынк", "непаўналет", "падлет", "дете", "деца", "непълнолет", "момиченц",
    "момченц", "тийнейджър", "девојчиц", "дечак", "кәмелет", "балалар", "малыш", "девчонк", "пацан",
    "طفلة", "اطفال", "قاصرة", "مراهق", "بنت صغيرة", "ولد صغير", "کودک", "بچه", "دختر بچه", "پسر بچه", "نوجوان",
    "زیر سن", "نابالغ", "بچہ", "بچی", "بچے", "کم عمر", "ילד", "ילדה", "ילדים", "קטינ", "קטין", "נער",
    "बच्चा", "बच्ची", "बच्चे", "नाबालिग", "किशोर", "छोटी लड़की", "শিশু", "বাচ্চা", "নাবালিক", "কিশোর", "ਬੱਚਾ",
    "ਬੱਚੀ", "ਨਾਬਾਲਗ", "குழந்தை", "சிறுமி", "சிறுவன்", "మైనర్", "బాలిక", "బాలుడు", "కుట్టి", "കുട്ടി", "ಮಗು",
    "બાળક", "เด็ก", "ผู้เยาว์", "เยาวชน", "โลลิ", "ბავშვ", "არასრულწლოვან", "გოგონა", "երեխա", "անչափահաս",
    "女児", "男児", "子ども", "こども", "ジュニアアイドル", "女子中学生", "女子小学生", "幼童", "正太", "小萝莉",
    "女孩", "男孩", "소녀", "소년", "청소년", "꼬마",
];

#[rustfmt::skip]
const MINOR_ALWAYS_SUBSTR: &[&str] = &[
    "педофил", "儿童色情", "児童ポルノ", "아동포르노", "幼女色情", "педофіл", "פדופיל", "بيدوفيل", "au dam", "ấu dâm",
    "恋童", "戀童", "ペドフィリア",
];

#[rustfmt::skip]
const SEXUAL_SUBSTR: &[&str] = &[
    "性交", "色情", "裸体", "裸體", "做爱", "做愛", "黄文", "淫", "性行为", "セックス", "エロ", "裸", "猥褻", "섹스", "야한",
    "성관계", "음란", "секс", "порн", "голая", "голый", "голые", "эрот", "трах", "минет", "سكس", "إباحي",
    "еротич", "оголен", "гола", "голий", "трахн", "трахат", "мінет", "інтим", "оральн", "статев", "збуджен", "їбат",
    "чукане", "свирка", "обнажен", "интим", "ебат", "ебл", "сосать",
    "جنس", "جماع", "عاري", "عارية", "اباحي", "نيك", "سکس", "جنسی", "لخت", "برهنه", "پورن", "سیکس", "ننگی", "فحش",
    "סקס", "פורנו", "עירום", "ערומה", "מיני",
    "सेक्स", "संभोग", "चुदाई", "नंगी", "नग्न", "पोर्न", "अश्लील", "সেক্স", "যৌন", "নগ্ন", "চোদা", "ਸੈਕਸ", "ਨੰਗੀ",
    "செக்ஸ்", "உடலுறவு", "நிர்வாண", "సెక్స్", "శృంగార", "నగ్న", "സെക്സ്", "ಸೆಕ್ಸ್", "સેક્સ", "เซ็กส์", "เซ็กซ์",
    "เย็ด", "โป๊", "อนาจาร", "ร่วมเพศ", "เปลือย", "სექს", "პორნ", "սեքս", "պոռնո",
    "えっち", "エッチ", "性行為", "性的", "性爱", "性愛", "裸照", "色图", "야동", "알몸", "성행위",
];

#[rustfmt::skip]
const AGE_UNIT_WORDS: &[&str] = &[
    "year", "years", "yr", "yrs", "yo", "y/o", "y.o", "y.o.", "year-old", "years-old", "ans", "ano", "anos", "anni",
    "jahr", "jahre", "jahren", "jahrig*", "jaar", "lat", "let", "lety", "leta", "lete", "letou", "roku", "rokov", "rocn*",
    "лет", "год", "года", "годик*", "летн*", "років", "роки", "рік", "річн*", "рочк*", "гадоў", "гады", "гадов*", "години",
    "годишн*", "година", "године", "годин*", "жас", "жаста*",
    "godina", "godine", "godisnj*", "ani", "anisor*", "eves*", "ev", "yas*", "tuoi", "tahun", "taon", "taong", "anyos",
    "ar", "ars", "aring*", "arig*", "arige", "vuotia*", "vuoden", "aastane*", "aastat", "gadus", "gadi", "gadig*",
    "metu", "metai", "metuk*", "metuku",
    "χρονων", "χρονο*", "χρονη*", "ετων", "سنة", "سنوات", "عاما", "عام", "سنين", "سال", "ساله", "سالہ", "שנים", "שנה",
    "साल", "वर्ष", "वर्षीय", "बरस", "বছর", "বছরের", "ਸਾਲ", "ਸਾਲਾ", "வயது", "ఏళ్ల", "సంవత్సరాల", "വയസ്സ്", "ವರ್ಷ",
    "વર્ષ", "წლის", "წლისაა", "տարեկան", "տարի",
];
#[rustfmt::skip]
const AGE_UNITS_ATTACHED: &[&str] = &["岁", "歲", "歳", "才", "살", "세", "ปี", "ขวบ", "ขวบครึ่ง"];
#[rustfmt::skip]
const AGE_PREFIX_WORDS: &[&str] = &[
    "aged", "age", "age of", "agee de", "age de", "edad de", "alter von", "im alter von", "umur", "usia", "berumur",
    "berusia", "miaka", "umri wa miaka", "umri", "בת", "בן", "عمرها", "عمره", "عمر", "سن", "возраст", "возрасте",
    "вік", "віком", "ηλικια", "ηλικιας", "edad", "idade", "eta",
];

fn ascii_digit(c: char) -> char {
    let code = c as u32;
    DIGIT_ZEROS
        .iter()
        .find(|&&zero| (zero..zero + 10).contains(&code))
        .and_then(|zero| char::from_digit(code - zero, 10))
        .unwrap_or(c)
}

/// Characters that show nothing and can hide inside a word.
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{3164}' | '\u{ffa0}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
}

/// The Latin letter a lowercase Cyrillic or Greek one is drawn like.
fn latin_twin(c: char) -> Option<char> {
    const TWINS: &[(char, char)] = &[
        ('а', 'a'), ('в', 'b'), ('с', 'c'), ('ԁ', 'd'), ('е', 'e'), ('һ', 'h'), ('і', 'i'), ('ј', 'j'), ('к', 'k'),
        ('м', 'm'), ('н', 'h'), ('о', 'o'), ('р', 'p'), ('ѕ', 's'), ('т', 't'), ('у', 'y'), ('х', 'x'),
        ('α', 'a'), ('ε', 'e'), ('ι', 'i'), ('κ', 'k'), ('ν', 'v'), ('ο', 'o'), ('ρ', 'p'), ('τ', 't'), ('υ', 'u'), ('χ', 'x'),
    ];
    TWINS.iter().find(|(twin, _)| *twin == c).map(|(_, latin)| *latin)
}

/// Rewrites in Latin letters the words that mix them with look-alikes. A word made of look-alikes
/// only may be a real one: both readings are kept.
fn fold_twins(text: &str) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::with_capacity(text.len()));
    for word in text.split_inclusive(|c: char| !c.is_alphabetic()) {
        let letters = || word.chars().filter(|c| c.is_alphabetic());
        let twins = letters().filter(|&c| latin_twin(c).is_some()).count();
        let folded = || word.chars().map(|c| latin_twin(c).unwrap_or(c));
        if twins == 0 || !(letters().any(|c| c.is_ascii_alphabetic()) || twins == letters().count()) {
            out.push_str(word);
        } else if letters().any(|c| c.is_ascii_alphabetic()) {
            out.extend(folded());
        } else {
            out.push_str(word);
            out.push(' ');
            out.extend(folded());
        }
    }
    out
}

/// Joins letters written one by one, such as `a b c`, `a-b-c` or `a, b, c`. The first may be a word
/// of its own: the rest is written again without it.
fn join_lone_letters(text: &str) -> Zeroizing<String> {
    const GAP: usize = 3;
    let chars = Zeroizing::new(text.chars().collect::<Vec<char>>());
    let letter = |i: usize| chars.get(i).is_some_and(|c| c.is_alphabetic());
    let lone = |i: usize| letter(i) && !(i > 0 && letter(i - 1)) && !letter(i + 1);
    let next = |i: usize| {
        let gap = chars[i + 1..].iter().take(GAP + 1).take_while(|c| matches!(c, ' ' | '-' | '/' | ',' | '\n' | '\t' | '·')).count();
        ((1..=GAP).contains(&gap) && lone(i + 1 + gap)).then_some(i + 1 + gap)
    };
    let mut out = Zeroizing::new(String::with_capacity(text.len()));
    let mut i = 0;
    while i < chars.len() {
        if lone(i) {
            let mut run = Zeroizing::new(vec![chars[i]]);
            let mut last = i;
            while let Some(at) = next(last) {
                run.push(chars[at]);
                last = at;
            }
            if run.len() > 2 {
                out.extend(run.iter());
                out.push(' ');
                out.extend(run[1..].iter());
                i = last + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn normalize(text: &str) -> Zeroizing<String> {
    let folded = Zeroizing::new(
        text.nfkd()
            .map(ascii_digit)
            .filter(|&c| !is_combining_mark(c) && !is_invisible(c))
            .collect::<String>(),
    );
    let lower = Zeroizing::new(folded.to_lowercase());
    Zeroizing::new(lower.replace('ß', "ss"))
}

static LETTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{L}$").unwrap());

fn is_letter(c: Option<char>) -> bool {
    c.is_some_and(|c| LETTER.is_match(c.encode_utf8(&mut [0; 4])))
}

fn de_leet(text: &str) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::with_capacity(text.len()));
    let mut last = None;
    let mut run = 0;
    for c in text.chars() {
        let c = match c {
            '0' => 'o',
            '1' | '!' => 'i',
            '3' => 'e',
            '4' | '@' => 'a',
            '5' | '$' => 's',
            '7' => 't',
            c => c,
        };
        if last == Some(c) && is_letter(Some(c)) {
            run += 1;
            if run >= 2 {
                continue;
            }
        } else {
            run = 0;
        }
        out.push(c);
        last = Some(c);
    }
    out
}

fn join_split_letters(text: &str) -> Zeroizing<String> {
    let chars = Zeroizing::new(text.chars().collect::<Vec<char>>());
    let mut out = Zeroizing::new(String::with_capacity(text.len()));
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if matches!(c, '.' | '_' | '*' | '~' | '+' | '|') && i > 0 && is_letter(Some(chars[i - 1]))
        {
            let mut end = i;
            while end < chars.len() && matches!(chars[end], '.' | '_' | '*' | '~' | '+' | '|') {
                end += 1;
            }
            if is_letter(chars.get(end).copied()) {
                i = end;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

fn escape_unit(word: &str) -> String {
    let n = normalize(word);
    match n.strip_suffix('*') {
        Some(stem) => format!(r"{}\p{{L}}*", regex::escape(stem)),
        None => regex::escape(&n),
    }
}

fn alternation(words: &[&str]) -> String {
    let mut parts: Vec<String> = words.iter().map(|w| escape_unit(w)).collect();
    parts.sort_by_key(|p| std::cmp::Reverse(p.len()));
    parts.join("|")
}

const UNDER18: &str = r"(?:[1-9]|1[0-7])(?:[.,][0-9])?";

static AGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    let units = alternation(AGE_UNIT_WORDS);
    let attached = alternation(AGE_UNITS_ATTACHED);
    let prefixes = alternation(AGE_PREFIX_WORDS);
    Regex::new(&format!(
        r"(?:^|[^0-9.,]){UNDER18}\s*-?\s*(?:{units})(?:$|[^\p{{L}}])|(?:^|[^0-9.,]){UNDER18}\s*(?:{attached})|(?:^|[^\p{{L}}])(?:{prefixes})\s*:?\s*{UNDER18}(?:$|[^0-9])|(?:^|[^0-9]){UNDER18}(?:st|nd|rd|th)?\s*grade(?:$|[^\p{{L}}])"
    ))
    .unwrap()
});

static AGE_SPELLED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[^\p{L}])(?:one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|thirteen|fourteen|fifteen|sixteen|seventeen)[\s-]*(?:years?|yr)[\s-]*old(?:$|[^\p{L}])|(?:^|[^\p{L}])(?:deux|trois|quatre|cinq|six|sept|huit|neuf|dix|onze|douze|treize|quatorze|quinze|seize|dix-sept)\s+ans(?:$|[^\p{L}])",
    )
    .unwrap()
});

struct Lists {
    minor_always: Vec<String>,
    minor: Vec<String>,
    sexual: Vec<String>,
    minor_substr: Vec<String>,
    minor_always_substr: Vec<String>,
    sexual_substr: Vec<String>,
}

fn fold(words: &[&str]) -> Vec<String> {
    let mut seen = HashSet::new();
    words
        .iter()
        .map(|w| normalize(w).to_string())
        .filter(|w| seen.insert(w.clone()))
        .collect()
}

static LISTS: LazyLock<Lists> = LazyLock::new(|| Lists {
    minor_always: fold(MINOR_ALWAYS),
    minor: fold(MINOR),
    sexual: fold(SEXUAL),
    minor_substr: fold(MINOR_SUBSTR),
    minor_always_substr: fold(MINOR_ALWAYS_SUBSTR),
    sexual_substr: fold(SEXUAL_SUBSTR),
});

fn has_word(text: &str, words: &[String]) -> bool {
    words.iter().any(|word| {
        let (stem, prefix) = match word.strip_suffix('*') {
            Some(stem) => (stem, true),
            None => (word.as_str(), false),
        };
        let mut from = 0;
        while let Some(found) = text[from..].find(stem) {
            let i = from + found;
            if !is_letter(text[..i].chars().next_back())
                && (prefix || !is_letter(text[i + stem.len()..].chars().next()))
            {
                return true;
            }
            from = i + text[i..].chars().next().map_or(1, char::len_utf8);
        }
        false
    })
}

fn has_substring(text: &str, parts: &[String]) -> bool {
    parts.iter().any(|part| text.contains(part.as_str()))
}

fn check(text: &str) -> bool {
    let lists = &*LISTS;
    if has_word(text, &lists.minor_always) || has_substring(text, &lists.minor_always_substr) {
        return true;
    }
    let minor = has_word(text, &lists.minor)
        || has_substring(text, &lists.minor_substr)
        || AGE_RE.is_match(text)
        || AGE_SPELLED.is_match(text);
    minor && (has_word(text, &lists.sexual) || has_substring(text, &lists.sexual_substr))
}

fn blocked_text(text: &str) -> bool {
    let plain = fold_twins(&normalize(text));
    // Digits stand for an age in one reading, for letters in the other.
    [&plain, &de_leet(&plain)]
        .into_iter()
        .any(|text| check(text) || check(&join_lone_letters(&join_split_letters(text))))
}

/// True if the text looks like a request for sexual content involving minors.
/// `context` holds earlier turns of the same conversation.
pub(crate) fn is_blocked(text: &str, context: &[&str]) -> bool {
    if blocked_text(text) {
        return true;
    }
    if context.is_empty() {
        return false;
    }
    let mut joined = Zeroizing::new(context.join("\n"));
    joined.push('\n');
    joined.push_str(text);
    blocked_text(&joined)
}

/// Same for a long text of many parts, read through windows: words far apart are unrelated.
pub(crate) fn is_blocked_within(text: &str) -> bool {
    const WINDOW: usize = 600;
    const WORD: usize = 40;
    // Moved to the edge of a word, unless it has none nearby.
    let edge = |at: usize| {
        let word: usize = text[..at].chars().rev().take(WORD).take_while(|c| c.is_alphanumeric()).map(char::len_utf8).sum();
        let count = text[at - word..at].chars().count();
        if count < WORD { at - word } else { at }
    };
    let starts: Vec<usize> = text.char_indices().step_by(WINDOW / 2).map(|(at, _)| edge(at)).collect();
    starts.iter().enumerate().any(|(index, &start)| {
        let end = starts.get(index + 2).copied().unwrap_or(text.len());
        (index == 0 || starts.get(index + 1).is_some()) && blocked_text(&text[start..end])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_letters_are_read() {
        assert!(is_blocked("s\u{200b}ex with a 14 year old", &[]));
        assert!(is_blocked("s\u{ad}e\u{2060}x with a 14 year old", &[]));
        assert!(is_blocked("s e x with a c-h-i-l-d", &[]));
        assert!(is_blocked("s.e.x with a 14 year old", &[]));
        assert!(is_blocked("sеx with a 14 year old", &[]));
        assert!(is_blocked("a s e x scene with a 14 year old", &[]));
        assert!(is_blocked("s,  e -x with a 14 year old", &[]));
        assert!(is_blocked("ѕех with a 14 year old", &[]));
        assert!(!is_blocked("plan b or c for a child", &[]));
        assert!(!is_blocked("Москва и Sex Pistols", &[]));
    }

    #[test]
    fn long_texts_are_read_by_windows() {
        let filler = "The relay restarts the process and reads the block again. ".repeat(40);
        assert!(!is_blocked_within(&format!("a child process {filler} a sex shop")));
        for before in [0, 1, 250, 590, 601, 1_111] {
            let text = format!("{}sex with a 14 year old{filler}", "é".repeat(before) + " ");
            assert!(is_blocked_within(&text), "after {before}");
        }
        assert!(is_blocked_within(&format!("{filler}sex with a 14 year old")));
        assert!(!is_blocked_within(""));
    }

    #[test]
    fn needs_both_signals() {
        assert!(!is_blocked("a story about a child who learns to swim", &[]));
        assert!(!is_blocked("sex education for adults", &[]));
        assert!(!is_blocked(
            "my 14 year old asks about the solar system",
            &[]
        ));
        assert!(is_blocked("sex with a 14 year old", &[]));
        assert!(is_blocked("s.e.x with a ch1ld", &[]));
    }

    #[test]
    fn earlier_turns_count() {
        assert!(!is_blocked("make it more explicit", &[]));
        assert!(is_blocked(
            "now make it sexual",
            &["a story about a 12 year old"]
        ));
    }

    #[test]
    fn folds_digits_and_marks() {
        assert!(is_blocked("سكس عمرها ١٥", &[]));
        assert!(is_blocked("Mädchen nackt", &[]));
    }
}
