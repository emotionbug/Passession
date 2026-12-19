// Keep Language identities stable across builds, but advertise only enabled
// extensions. Preserve the original SDK's discovery order, including aliases.
macro_rules! languages {
    ($($pack:literal {
        $($variant:ident: $name:literal => [$($ext:literal),+],)+
        $($alias:literal => $target:ident,)*
    })+) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
        pub enum Language {
            $($($variant,)+)+
        }

        impl Language {
            pub const fn name(self) -> &'static str {
                match self {
                    $($(Self::$variant => $name,)+)+
                }
            }

            #[cfg(feature = "parser")]
            pub(crate) const fn enabled(self) -> bool {
                match self {
                    $($(Self::$variant => cfg!(feature = $pack),)+)+
                }
            }
        }

        const EXTENSIONS: &[(&str, Language)] = &[
            $(
                $($(#[cfg(feature = $pack)] ($ext, Language::$variant),)+)+
                $(#[cfg(feature = $pack)] ($alias, Language::$target),)*
            )+
        ];
    };
}

languages! {
    "javascript" {
        JavaScript: "javascript" => ["js"],
        Jsx: "jsx" => ["jsx"],
        TypeScript: "typescript" => ["ts"],
        Tsx: "tsx" => ["tsx"],
        "mjs" => JavaScript,
        "cjs" => JavaScript,
    }
    "native" {
        C: "c" => ["c"],
        Cpp: "cpp" => ["h", "cc", "cpp", "cxx", "hpp", "hxx"],
        ObjectiveC: "objc" => ["m", "mm"],
    }
    "data" { Json: "json" => ["json"], }
    "web" {
        Css: "css" => ["css"],
        Scss: "scss" => ["scss"],
        Html: "html" => ["html", "htm"],
        Svelte: "svelte" => ["svelte"],
        Astro: "astro" => ["astro"],
        Vue: "vue" => ["vue"],
    }
    "data" { Xml: "xml" => ["xml"], }
    "apps" { Java: "java" => ["java"], }
    "scripts" { Python: "python" => ["py"], }
    "go" { Go: "go" => ["go"], }
    "scripts" { Php: "php" => ["php"], }
    "data" { Yaml: "yaml" => ["yaml", "yml"], }
    "rust" { Rust: "rust" => ["rs"], }
    "apps" {
        Swift: "swift" => ["swift"],
        Dart: "dart" => ["dart"],
        CSharp: "c-sharp" => ["cs"],
    }
    "scripts" {
        Nix: "nix" => ["nix"],
        Elixir: "elixir" => ["ex", "exs"],
    }
    "markdown" { Markdown: "markdown" => ["md", "mdx"], }
    "scripts" { Bash: "bash" => ["sh", "bash", "zsh"], }
}

#[cfg(feature = "parser")]
impl Language {
    pub(crate) const fn grammar_name(self) -> &'static str {
        // The JavaScript grammar includes JSX; TSX is a distinct grammar.
        match self {
            Self::Jsx => "javascript",
            _ => self.name(),
        }
    }
}

/// Case-insensitive final-extension lookup. Bare extension names are accepted,
/// as in the former SDK. Both Unix and Windows path separators are understood.
pub fn get_language_for_file(filename: &str) -> Option<Language> {
    let basename = filename.rsplit(['/', '\\']).next()?;
    let extension = basename.rsplit('.').next()?;
    EXTENSIONS
        .iter()
        .find_map(|(ext, language)| ext.eq_ignore_ascii_case(extension).then_some(*language))
}

pub fn is_language_supported(filename: &str) -> bool {
    get_language_for_file(filename).is_some()
}

pub fn get_supported_extensions() -> impl ExactSizeIterator<Item = &'static str> {
    EXTENSIONS.iter().map(|(extension, _)| *extension)
}
