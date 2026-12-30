//! 静态命令表：宿主按前缀订阅，插件按完整命令词分派。

/// 一个规范命令及其别名。路径可含多个词，动作通常为插件自己的枚举。
pub struct Command<A> {
    name: &'static str,
    aliases: &'static [&'static str],
    action: A,
}

impl<A> Command<A> {
    pub const fn new(name: &'static str, action: A) -> Self {
        Self {
            name,
            aliases: &[],
            action,
        }
    }

    /// 每个别名都是独立的完整路径。
    pub const fn aliases(mut self, aliases: &'static [&'static str]) -> Self {
        self.aliases = aliases;
        self
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CommandMatch<'a, A> {
    pub action: A,
    /// 规范路径，即使通过别名调用也不变。
    pub name: &'static str,
    /// 实际命中的注册路径（可能是别名）。
    pub matched: &'static str,
    /// 原消息中最后一个命令词之后的全部内容，含空格、换行等分隔符。
    pub rest: &'a str,
}

pub struct CommandRegistry<A: 'static> {
    entries: &'static [Command<A>],
}

impl<A: Copy> CommandRegistry<A> {
    pub const fn new(entries: &'static [Command<A>]) -> Self {
        Self { entries }
    }

    fn paths(&self) -> impl Iterator<Item = (&'static Command<A>, &'static str)> {
        self.entries.iter().flat_map(|entry| {
            std::iter::once(entry.name)
                .chain(entry.aliases.iter().copied())
                .map(move |path| (entry, path))
        })
    }

    /// 导出 `Subscribe.commands`。宿主使用 starts_with，已被较短前缀覆盖的首词无需重复订阅。
    pub fn commands(&self) -> Vec<String> {
        let mut roots: Vec<String> = Vec::new();
        for root in self
            .paths()
            .filter_map(|(_, path)| path.split_whitespace().next())
        {
            if roots.iter().any(|p| root.starts_with(p)) {
                continue;
            }
            roots.retain(|p| !p.starts_with(root));
            roots.push(root.to_owned());
        }
        roots
    }

    /// 从消息开头按完整词匹配，词间允许任意空白。优先最长路径，同长取先注册者。
    pub fn resolve<'a>(&self, text: &'a str) -> Option<CommandMatch<'a, A>> {
        self.paths()
            .filter_map(|(entry, matched)| {
                Some(CommandMatch {
                    action: entry.action,
                    name: entry.name,
                    matched,
                    rest: strip_path(text, matched)?,
                })
            })
            .min_by_key(|m| m.rest.len())
    }
}

fn strip_path<'a>(text: &'a str, path: &str) -> Option<&'a str> {
    let mut words = path.split_whitespace();
    let mut rest = text.strip_prefix(words.next()?)?;
    for word in words {
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        rest = rest.trim_start().strip_prefix(word)?;
    }
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscribed_alias_selects_longest_whole_path_and_keeps_input() {
        const ROUTES: CommandRegistry<bool> = CommandRegistry::new(&[
            Command::new("/draw", false),
            Command::new("/draw direct", true).aliases(&["/绘图 直接"]),
        ]);
        let text = "/绘图\t直接\r\n  纸鹤 ";
        assert!(ROUTES.commands().iter().any(|p| text.starts_with(p)));
        let hit = ROUTES.resolve(text).unwrap();
        assert_eq!((hit.name, hit.rest), ("/draw direct", "\r\n  纸鹤 "));
        assert!(ROUTES.resolve("/draw  direct A").unwrap().action);
        assert!(!ROUTES.resolve("/draw direction").unwrap().action);
        assert!(ROUTES.resolve("/drawer").is_none());
    }
}
