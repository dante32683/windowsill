//! TeX math (`$...$` and `$$...$$`) as plain Unicode text, so math reads naturally without a math engine: `6^3`
//! becomes `6³`, `x_1` becomes `x₁`, `\le` becomes `≤`, and `\frac{a}{b}` becomes `a/b`. It covers the symbols,
//! letters, fonts, and scripts that notes and write-ups use. Anything else keeps its TeX source (`\binom{n}{k}`
//! stays as written), and the layout sets all math in the math font, so it still reads as math.

/// Braces and arguments nested deeper than this keep their source as written, so a hostile document can't exhaust
/// the stack (`\sqrt\sqrt...` nests without braces), and nested accents can't multiply the text past this many marks.
const MAX_DEPTH: usize = 32;

/// The Unicode text for TeX math source. Spaces collapse as TeX's do, and `\\` (a display's line break) breaks
/// the line.
pub(super) fn to_unicode(src: &str) -> String {
    let mut reader = Reader { chars: src.chars().collect(), at: 0, depth: 0 };
    let mut out = String::new();
    reader.expr(&mut out, false);
    tidy(&out)
}

struct Reader {
    chars: Vec<char>,
    at: usize,
    depth: usize,
}

impl Reader {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += 1;
        Some(c)
    }

    fn skip_spaces(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.at += 1;
        }
    }

    /// Converts up to the end, or, inside a group, up to and past its closing brace.
    fn expr(&mut self, out: &mut String, in_group: bool) {
        while let Some(c) = self.next() {
            match c {
                '}' if in_group => return,
                '{' => self.group(out),
                '\\' => self.command(out),
                '^' | '_' => {
                    let arg = self.argument();
                    out.push_str(&script(&arg, c == '^'));
                }
                '-' => out.push('−'),
                '\'' => out.push('′'),
                '~' => out.push(' '),
                // Column marks in aligned displays.
                '&' => out.push(' '),
                c if c.is_whitespace() => out.push(' '),
                c => out.push(c),
            }
        }
    }

    /// A group's contents, its opening brace already read. Past `MAX_DEPTH` the group keeps its source.
    fn group(&mut self, out: &mut String) {
        if self.depth >= MAX_DEPTH {
            out.push('{');
            out.push_str(&self.raw_group());
            out.push('}');
            return;
        }
        self.depth += 1;
        self.expr(out, true);
        self.depth -= 1;
    }

    /// A group's source as written (for `\text`), its opening brace already read; nested braces stay balanced.
    fn raw_group(&mut self) -> String {
        let mut depth = 0usize;
        let mut s = String::new();
        while let Some(c) = self.next() {
            match c {
                '{' => depth += 1,
                '}' if depth == 0 => break,
                '}' => depth -= 1,
                _ => {}
            }
            s.push(c);
        }
        s
    }

    /// A script's or command's argument: a braced group, a command, or one character, converted.
    fn argument(&mut self) -> String {
        self.skip_spaces();
        let mut out = String::new();
        if self.depth >= MAX_DEPTH {
            out.extend(&self.chars[self.at..]);
            self.at = self.chars.len();
            return out;
        }
        self.depth += 1;
        match self.next() {
            Some('{') => self.group(&mut out),
            Some('\\') => self.command(&mut out),
            Some('-') => out.push('−'),
            Some(c) => out.push(c),
            None => {}
        }
        self.depth -= 1;
        out
    }

    /// An optional `[...]` argument's source (`\sqrt[3]`), or None when the next character isn't `[`.
    fn optional(&mut self) -> Option<String> {
        if self.peek() != Some('[') {
            return None;
        }
        self.at += 1;
        let mut s = String::new();
        while let Some(c) = self.next() {
            if c == ']' {
                break;
            }
            s.push(c);
        }
        Some(s)
    }

    /// A braced argument's source as written, or one character when there is no brace.
    fn raw_argument(&mut self) -> String {
        self.skip_spaces();
        match self.next() {
            Some('{') => self.raw_group(),
            Some(c) => c.to_string(),
            None => String::new(),
        }
    }

    /// A command, its backslash already read.
    fn command(&mut self, out: &mut String) {
        let mut name = String::new();
        while let Some(c) = self.peek().filter(char::is_ascii_alphabetic) {
            name.push(c);
            self.at += 1;
        }
        if name.is_empty() {
            match self.next() {
                Some(',') => out.push('\u{2009}'),
                Some(':' | ';' | ' ') => out.push(' '),
                Some('!') | None => {}
                Some('\\') => out.push('\n'),
                Some('|') => out.push('‖'),
                Some(c) => out.push(c),
            }
            return;
        }
        if let Some(symbol) = symbol(&name) {
            out.push_str(symbol);
            return;
        }
        match name.as_str() {
            "frac" | "dfrac" | "tfrac" => {
                let (top, bottom) = (self.argument(), self.argument());
                out.push_str(&operand(&top));
                out.push('/');
                out.push_str(&operand(&bottom));
            }
            "sqrt" => {
                let index = self.optional();
                let arg = self.argument();
                match index.as_deref().map(str::trim) {
                    None | Some("" | "2") => out.push('√'),
                    Some("3") => out.push('∛'),
                    Some("4") => out.push('∜'),
                    Some(n) => {
                        out.push_str(&script(&to_unicode(n), true));
                        out.push('√');
                    }
                }
                out.push_str(&operand(&arg));
            }
            "text" | "textrm" | "textit" | "textbf" | "textsf" | "texttt" | "mbox" => out.push_str(&self.raw_argument()),
            "mathrm" | "mathit" | "mathbf" | "mathsf" | "mathtt" | "boldsymbol" | "operatorname" => {
                // `\operatorname*` only moves limits.
                if name == "operatorname" && self.peek() == Some('*') {
                    self.at += 1;
                }
                out.push_str(&self.argument())
            }
            "mathcal" | "mathscr" => out.extend(self.argument().chars().map(script_letter)),
            "mathbb" => out.extend(self.argument().chars().map(double_struck)),
            "hat" | "widehat" => out.push_str(&accent(&self.argument(), '\u{0302}')),
            "bar" | "overline" => out.push_str(&accent(&self.argument(), '\u{0305}')),
            "tilde" | "widetilde" => out.push_str(&accent(&self.argument(), '\u{0303}')),
            "vec" => out.push_str(&accent(&self.argument(), '\u{20D7}')),
            "dot" => out.push_str(&accent(&self.argument(), '\u{0307}')),
            "not" => out.push_str(&accent(&self.argument(), '\u{0338}')),
            "pmod" => {
                let arg = self.argument();
                out.push_str(&format!(" (mod {arg})"));
            }
            // Sizing only: the delimiter that follows prints as itself, and `\left.` prints nothing.
            "left" | "right" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl" | "Bigr" | "displaystyle"
            | "textstyle" => {
                self.skip_spaces();
                if self.peek() == Some('.') {
                    self.at += 1;
                }
            }
            // An environment's name (`aligned`, `cases`) carries no text; its rows break at `\\`.
            "begin" | "end" => {
                let environment = self.raw_argument();
                // An array's column spec (`\begin{array}{cc}`) is layout, not text.
                if name == "begin" && matches!(environment.as_str(), "array" | "tabular") && self.peek() == Some('{') {
                    self.at += 1;
                    self.raw_group();
                }
            }
            _ => {
                out.push('\\');
                out.push_str(&name);
                while self.peek() == Some('{') {
                    self.at += 1;
                    out.push('{');
                    out.push_str(&self.raw_group());
                    out.push('}');
                }
            }
        }
    }
}

/// A fraction's or root's operand: as it is when it is one number or name, else in parentheses.
fn operand(s: &str) -> String {
    let s = s.trim();
    if s.chars().all(char::is_alphanumeric) { s.to_string() } else { format!("({s})") }
}

/// A script in Unicode's superscript or subscript letters when every character has one, else written out:
/// `x^{\pi}` becomes `x^π`, and `x^{a b}` becomes `x^(a b)`.
fn script(arg: &str, sup: bool) -> String {
    let arg = arg.trim();
    let map = if sup { superscript } else { subscript };
    if let Some(mapped) = arg.chars().map(map).collect::<Option<String>>()
        && !mapped.is_empty()
    {
        return mapped;
    }
    let mark = if sup { '^' } else { '_' };
    match arg.chars().count() {
        0 => mark.to_string(),
        1 => format!("{mark}{arg}"),
        _ => format!("{mark}({arg})"),
    }
}

/// Accents mark arguments up to this long (a letter or a short name in practice); a longer one stays unmarked, so
/// nested accents over a long argument can't multiply a document's text.
const MAX_ACCENT_CHARS: usize = 16;

/// The mark after each base character of `arg`, not after the marks an inner accent added, so nested accents add
/// one mark per letter each instead of doubling the text.
fn accent(arg: &str, mark: char) -> String {
    if arg.chars().count() > MAX_ACCENT_CHARS {
        return arg.to_string();
    }
    let mut out = String::new();
    for c in arg.chars() {
        out.push(c);
        if !is_combining_mark(c) {
            out.push(mark);
        }
    }
    out
}

/// The combining marks `accent` writes: Combining Diacritical Marks, and the ones for symbols (`\vec`'s arrow).
fn is_combining_mark(c: char) -> bool {
    matches!(c, '\u{0300}'..='\u{036F}' | '\u{20D0}'..='\u{20FF}')
}

/// Collapses runs of spaces to one, and trims each line.
fn tidy(s: &str) -> String {
    let lines: Vec<String> = s
        .split('\n')
        .map(|line| {
            let mut out = String::new();
            for c in line.chars() {
                if c == ' ' && (out.is_empty() || out.ends_with(' ')) {
                    continue;
                }
                out.push(c);
            }
            out.trim_end().to_string()
        })
        .collect();
    lines.join("\n").trim_matches('\n').to_string()
}

fn superscript(c: char) -> Option<char> {
    let digits = "⁰¹²³⁴⁵⁶⁷⁸⁹";
    if let Some(d) = c.to_digit(10) {
        return digits.chars().nth(d as usize);
    }
    Some(match c {
        '+' => '⁺',
        '-' | '−' => '⁻',
        '=' => '⁼',
        '(' => '⁽',
        ')' => '⁾',
        '′' => '′',
        'a' => 'ᵃ',
        'b' => 'ᵇ',
        'c' => 'ᶜ',
        'd' => 'ᵈ',
        'e' => 'ᵉ',
        'f' => 'ᶠ',
        'g' => 'ᵍ',
        'h' => 'ʰ',
        'i' => 'ⁱ',
        'j' => 'ʲ',
        'k' => 'ᵏ',
        'l' => 'ˡ',
        'm' => 'ᵐ',
        'n' => 'ⁿ',
        'o' => 'ᵒ',
        'p' => 'ᵖ',
        'r' => 'ʳ',
        's' => 'ˢ',
        't' => 'ᵗ',
        'u' => 'ᵘ',
        'v' => 'ᵛ',
        'w' => 'ʷ',
        'x' => 'ˣ',
        'y' => 'ʸ',
        'z' => 'ᶻ',
        'A' => 'ᴬ',
        'B' => 'ᴮ',
        'D' => 'ᴰ',
        'E' => 'ᴱ',
        'G' => 'ᴳ',
        'H' => 'ᴴ',
        'I' => 'ᴵ',
        'J' => 'ᴶ',
        'K' => 'ᴷ',
        'L' => 'ᴸ',
        'M' => 'ᴹ',
        'N' => 'ᴺ',
        'O' => 'ᴼ',
        'P' => 'ᴾ',
        'R' => 'ᴿ',
        'T' => 'ᵀ',
        'U' => 'ᵁ',
        'V' => 'ⱽ',
        'W' => 'ᵂ',
        _ => return None,
    })
}

fn subscript(c: char) -> Option<char> {
    let digits = "₀₁₂₃₄₅₆₇₈₉";
    if let Some(d) = c.to_digit(10) {
        return digits.chars().nth(d as usize);
    }
    Some(match c {
        '+' => '₊',
        '-' | '−' => '₋',
        '=' => '₌',
        '(' => '₍',
        ')' => '₎',
        'a' => 'ₐ',
        'e' => 'ₑ',
        'h' => 'ₕ',
        'i' => 'ᵢ',
        'j' => 'ⱼ',
        'k' => 'ₖ',
        'l' => 'ₗ',
        'm' => 'ₘ',
        'n' => 'ₙ',
        'o' => 'ₒ',
        'p' => 'ₚ',
        'r' => 'ᵣ',
        's' => 'ₛ',
        't' => 'ₜ',
        'u' => 'ᵤ',
        'v' => 'ᵥ',
        'x' => 'ₓ',
        'β' => 'ᵦ',
        'γ' => 'ᵧ',
        'ρ' => 'ᵨ',
        'φ' => 'ᵩ',
        'χ' => 'ᵪ',
        _ => return None,
    })
}

/// `\mathcal`'s letters: Unicode's script capitals, where several sit in the Letterlike Symbols block.
fn script_letter(c: char) -> char {
    match c {
        'B' => 'ℬ',
        'E' => 'ℰ',
        'F' => 'ℱ',
        'H' => 'ℋ',
        'I' => 'ℐ',
        'L' => 'ℒ',
        'M' => 'ℳ',
        'R' => 'ℛ',
        'A'..='Z' => char::from_u32(0x1D49C + (c as u32 - 'A' as u32)).unwrap_or(c),
        _ => c,
    }
}

/// `\mathbb`'s letters: Unicode's double-struck capitals, where several sit in the Letterlike Symbols block.
fn double_struck(c: char) -> char {
    match c {
        'C' => 'ℂ',
        'H' => 'ℍ',
        'N' => 'ℕ',
        'P' => 'ℙ',
        'Q' => 'ℚ',
        'R' => 'ℝ',
        'Z' => 'ℤ',
        'A'..='Z' => char::from_u32(0x1D538 + (c as u32 - 'A' as u32)).unwrap_or(c),
        '1' => '𝟙',
        _ => c,
    }
}

/// The commands that stand for one symbol, letter, or function name.
fn symbol(name: &str) -> Option<&'static str> {
    Some(match name {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ϵ",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "ϕ",
        "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        "times" => "×",
        "cdot" => "⋅",
        "div" => "÷",
        "pm" => "±",
        "mp" => "∓",
        "ast" => "∗",
        "star" => "⋆",
        "circ" => "∘",
        "bullet" => "∙",
        "oplus" => "⊕",
        "otimes" => "⊗",
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "ne" | "neq" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "ll" => "≪",
        "gg" => "≫",
        "to" | "rightarrow" => "→",
        "gets" | "leftarrow" => "←",
        "leftrightarrow" => "↔",
        "Rightarrow" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" => "⇔",
        "implies" => "⟹",
        "impliedby" => "⟸",
        "iff" => "⟺",
        "mapsto" => "↦",
        "longrightarrow" => "⟶",
        "longleftarrow" => "⟵",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "emptyset" | "varnothing" => "∅",
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "subseteq" => "⊆",
        "subsetneq" => "⊊",
        "supset" => "⊃",
        "supseteq" => "⊇",
        "cup" => "∪",
        "cap" => "∩",
        "bigcup" => "⋃",
        "bigcap" => "⋂",
        "setminus" => "∖",
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "neg" | "lnot" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "infty" => "∞",
        "partial" => "∂",
        "nabla" => "∇",
        "sum" => "∑",
        "prod" => "∏",
        "int" => "∫",
        "oint" => "∮",
        "dots" | "ldots" => "…",
        "cdots" => "⋯",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "ell" => "ℓ",
        "hbar" => "ℏ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "aleph" => "ℵ",
        "angle" => "∠",
        "perp" | "bot" => "⊥",
        "top" => "⊤",
        "parallel" => "∥",
        "mid" => "∣",
        "nmid" => "∤",
        "vdash" => "⊢",
        "models" => "⊨",
        "square" | "Box" => "□",
        "blacksquare" => "■",
        "qed" => "∎",
        "triangle" => "△",
        "langle" => "⟨",
        "rangle" => "⟩",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "lbrace" => "{",
        "rbrace" => "}",
        "vert" | "lvert" | "rvert" => "|",
        "Vert" | "lVert" | "rVert" => "‖",
        "backslash" => "\\",
        "prime" => "′",
        "dagger" => "†",
        "colon" => ":",
        "quad" => "\u{2003}",
        "qquad" => "\u{2003}\u{2003}",
        "sin" => "sin",
        "cos" => "cos",
        "tan" => "tan",
        "log" => "log",
        "ln" => "ln",
        "exp" => "exp",
        "max" => "max",
        "min" => "min",
        "lim" => "lim",
        "sup" => "sup",
        "inf" => "inf",
        "det" => "det",
        "gcd" => "gcd",
        "deg" => "deg",
        "arg" => "arg",
        "dim" => "dim",
        "ker" => "ker",
        "bmod" | "mod" => "mod",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::to_unicode;

    #[test]
    fn scripts_use_unicode_superscripts_and_subscripts() {
        assert_eq!(to_unicode("6^3 = 216"), "6³ = 216");
        assert_eq!(to_unicode("x_1 + x_{12}"), "x₁ + x₁₂");
        assert_eq!(to_unicode("C_1, \\dots, C_k"), "C₁, …, Cₖ");
        assert_eq!(to_unicode("n^d"), "nᵈ");
        assert_eq!(to_unicode("e^{-1}"), "e⁻¹");
    }

    #[test]
    fn a_script_without_unicode_forms_is_written_out() {
        assert_eq!(to_unicode("x^{\\pi}"), "x^π");
        assert_eq!(to_unicode("x_{a b}"), "x_(a b)");
        assert_eq!(to_unicode("2^{q}"), "2^q");
    }

    #[test]
    fn symbols_and_letters() {
        assert_eq!(to_unicode("2 \\times 148 = 296 > 216"), "2 × 148 = 296 > 216");
        assert_eq!(to_unicode("2(148 - 7k) \\le 216 - 2k"), "2(148 − 7k) ≤ 216 − 2k");
        assert_eq!(to_unicode("r \\ne m"), "r ≠ m");
        assert_eq!(to_unicode("M = B = \\emptyset"), "M = B = ∅");
        assert_eq!(to_unicode("v \\to 5 - v"), "v → 5 − v");
        assert_eq!(to_unicode("1 \\leftrightarrow 2"), "1 ↔ 2");
        assert_eq!(to_unicode("\\alpha + \\Omega \\approx \\pi"), "α + Ω ≈ π");
        assert_eq!(to_unicode("a \\cdot b \\ge 0"), "a ⋅ b ≥ 0");
    }

    #[test]
    fn fonts_and_text() {
        assert_eq!(to_unicode("\\mathcal{E}"), "ℰ");
        assert_eq!(to_unicode("\\mathbb{Z}^d"), "ℤᵈ");
        assert_eq!(to_unicode("\\mathrm{Win}(M \\cup \\{m\\}, B \\cup \\{r\\})"), "Win(M ∪ {m}, B ∪ {r})");
        assert_eq!(to_unicode("\\{\\ell \\cap C_i : \\ell \\in L_i, \\ \\ell \\text{ live}\\}"), "{ℓ ∩ Cᵢ : ℓ ∈ Lᵢ, ℓ live}");
        assert_eq!(to_unicode("48 \\times 24 = 1{,}152"), "48 × 24 = 1,152");
    }

    #[test]
    fn fractions_bracket_compound_operands() {
        assert_eq!(to_unicode("\\frac{8^3 - 6^3}{2} = \\frac{512 - 216}{2} = 148."), "(8³ − 6³)/2 = (512 − 216)/2 = 148.");
        assert_eq!(to_unicode("\\frac12"), "1/2");
        assert_eq!(to_unicode("\\frac{a}{b + c}"), "a/(b + c)");
        assert_eq!(to_unicode("\\sqrt{2}"), "√2");
    }

    #[test]
    fn displays_break_rows_and_drop_environment_names() {
        assert_eq!(to_unicode("\\begin{aligned} a &= b \\\\ c &= d \\end{aligned}"), "a = b\nc = d");
        assert_eq!(to_unicode("\\left( x \\right."), "( x");
    }

    #[test]
    fn unknown_commands_keep_their_source() {
        assert_eq!(to_unicode("\\binom{n}{k}"), "\\binom{n}{k}");
        assert_eq!(to_unicode("\\foo + 1"), "\\foo + 1");
        assert_eq!(to_unicode("a \\unknown{x^2} b"), "a \\unknown{x^2} b");
    }

    #[test]
    fn roots_operators_and_arrays() {
        assert_eq!(to_unicode("\\sqrt[3]{x} + \\sqrt[n]{y}"), "∛x + ⁿ√y");
        assert_eq!(to_unicode("\\operatorname*{arg\\,max}_x"), "arg\u{2009}maxₓ");
        assert_eq!(to_unicode("\\begin{array}{cc} a & b \\end{array}"), "a b");
    }

    #[test]
    fn nested_commands_and_accents_stay_bounded() {
        // A chain of commands nests through arguments, not braces: it must not exhaust the stack.
        let chain = format!("{}x", "\\sqrt".repeat(100_000));
        assert!(to_unicode(&chain).contains('x'));
        let fractions = format!("{}x", "\\frac".repeat(100_000));
        assert!(!to_unicode(&fractions).is_empty());
        // Nested accents add a mark each, at most `MAX_DEPTH` of them, instead of doubling.
        let accents = to_unicode(&format!("{}x", "\\not".repeat(60)));
        assert!(accents.chars().count() < 400, "{} chars", accents.chars().count());
        let long = format!("{}{{{}}}", "\\not".repeat(30), "a".repeat(10_000));
        assert!(to_unicode(&long).chars().count() < 10_100, "accents over a long argument leave it unmarked");
        assert_eq!(to_unicode("\\hat{\\bar{x}}"), "x\u{0302}\u{0305}");
    }

    #[test]
    fn deep_and_unbalanced_braces_stay_safe() {
        let deep = format!("{}x{}", "{".repeat(100_000), "}".repeat(100_000));
        assert!(to_unicode(&deep).contains('x'));
        assert_eq!(to_unicode("{x"), "x");
        assert_eq!(to_unicode("x}"), "x}");
        assert_eq!(to_unicode("x^"), "x^");
        assert_eq!(to_unicode("\\"), "");
    }
}
