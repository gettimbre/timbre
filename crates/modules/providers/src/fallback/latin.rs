//! Cyrillic spellings of titles and names in Latin letters.

/// Cyrillic letters (Russian and Kazakh) in Latin. With `canonical`, the
/// spellings romanizations disagree on collapse to one form, for comparing.
pub(super) fn transliterate(word: &str, canonical: bool) -> String {
    let mut out = String::with_capacity(word.len());
    for ch in word.chars() {
        let latin = match ch {
            'а' | 'ә' => "a",
            'б' => "b",
            'в' => "v",
            'г' | 'ғ' => "g",
            'д' => "d",
            'е' | 'ё' | 'э' => "e",
            'ж' => "zh",
            'з' => "z",
            'и' | 'й' | 'і' => "i",
            'к' | 'қ' => "k",
            'л' => "l",
            'м' => "m",
            'н' | 'ң' => "n",
            'о' | 'ө' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' | 'ұ' | 'ү' => "u",
            'ф' => "f",
            'х' | 'һ' => "kh",
            'ц' => "ts",
            'ч' => "ch",
            'ш' | 'щ' => "sh",
            'ъ' | 'ь' => "",
            'ы' => "y",
            'ю' => "yu",
            'я' => "ya",
            _ => {
                out.push(ch);
                continue;
            }
        };
        out.push_str(latin);
    }
    if canonical {
        for (spelled, canon) in [
            ("kh", "h"),
            ("zh", "j"),
            ("q", "k"),
            ("iu", "yu"),
            ("ia", "ya"),
        ] {
            out = out.replace(spelled, canon);
        }
    }
    out
}
