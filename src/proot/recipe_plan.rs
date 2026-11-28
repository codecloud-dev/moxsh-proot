//! 配方 dry-run / 差异预览（运行前看懂它将改什么）。
//!
//! 对标 Terraform plan / distrobox enter --dry-run：**不执行脚本**，只做静态
//! 分析，列出「将装哪些包 / 写哪些文件 / 动哪些配置」，并给出脚本 SHA-256
//! 摘要（让同一份配方在不同版本可核对，避免"一键桌面把系统改乱"）。
//!
//! # 为什么静态分析而非真跑
//! - 配方在容器内执行、需要 ptrace 引擎与已装发行版；dry-run 要在**安装前**
//!   就能看，故只能读脚本文本。
//! - 脚本是 shell 逃生舱（图灵完备），静态分析只保证"尽力提取、列出意图"，
//!   不做安全沙箱判定；输出明确标注「静态推测，实际以执行为准」。
//! - 分析纯函数、零副作用、零依赖，NDK 可编。

use std::collections::BTreeSet;

use crate::proot::recipe::RecipeIndex;
use crate::proot::{ProotError, ProotResult};

/// 配方预览报告。
#[derive(Debug, Clone, Default)]
pub struct RecipePlan {
    pub recipe_id: String,
    pub recipe_name: String,
    /// 将要安装的包（去重、排序）。
    pub packages: Vec<String>,
    /// 识别到的写入目标文件路径（去重、排序）。
    pub write_targets: Vec<String>,
    /// 识别到的配置改动（如 sed -i、env 变量赋值）。
    pub config_changes: Vec<String>,
    /// 脚本 SHA-256（十六进制）。
    pub sha256: String,
    /// 脚本行数（体量参考）。
    pub lines: usize,
    /// 是否为付费/专属配方。
    pub gated: bool,
}

/// 把字节转成小写十六进制。
fn hex(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(H[(b >> 4) as usize] as char);
        s.push(H[(b & 0x0f) as usize] as char);
    }
    s
}

/// 去掉行尾注释（仅认 `#` 前有空白或行首，避免误伤 URL 的 `#`）。
fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return &line[..i];
        }
        i += 1;
    }
    line
}

/// 判定一个 token 是否为"包名"（避免把 `||`、`-y`、`$FAM` 当包）。
fn is_pkg_token(tok: &str) -> bool {
    if tok.is_empty() || tok.starts_with('-') || tok.starts_with('$') {
        return false;
    }
    tok.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+' | b':'))
}

/// 把 `$VAR` / `${VAR}` 用变量表展开成字面路径（只展开已知变量，未知原样保留）。
fn expand_vars(tok: &str, vars: &std::collections::BTreeMap<String, String>) -> String {
    let mut out = tok.to_string();
    // 长名优先，避免 `$ENV` 抢先匹配 `$ENVF`。
    let mut keys: Vec<&String> = vars.keys().collect();
    keys.sort_by_key(|k| std::cmp::Reverse(k.len()));
    for k in keys {
        let v = &vars[k];
        out = out.replace(&format!("${{{}}}", k), v);
        out = out.replace(&format!("${}", k), v);
    }
    out
}

/// 静态分析一段配方脚本，生成预览报告（不执行）。
pub fn analyze(recipe_id: &str, recipe_name: &str, script: &str, gated: bool) -> RecipePlan {
    let mut packages = BTreeSet::new();
    let mut writes = BTreeSet::new();
    let mut configs = BTreeSet::new();

    // 第 0 遍：收集 `VAR=/path` / `VAR=/path` 形式的变量赋值，供后面展开路径。
    let mut vars: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for raw in script.lines() {
        let line = strip_comment(raw).trim();
        for tok in line.split_whitespace() {
            if let Some(eq) = tok.find('=') {
                let key = &tok[..eq];
                let val = tok[eq + 1..].trim_matches(|c: char| c == '"' || c == '\'');
                if !key.is_empty()
                    && key.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
                    && !key.starts_with('_')
                    && val.starts_with('/')
                {
                    vars.insert(key.to_string(), val.to_string());
                }
            }
        }
    }

    for raw in script.lines() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }

        // 1) 包安装：pkginstall / apt-get install / apt install / apk add / yum|dnf install / pacman -S。
        for (cmd, skip) in [
            ("pkginstall", 1usize),
            ("apt-get install", 2),
            ("apt install", 2),
            ("apk add", 2),
            ("yum install", 2),
            ("dnf install", 2),
            ("pacman -S", 2),
        ] {
            if let Some(pos) = line.find(cmd) {
                // 命中必须在词首（前面是空白/|/;&/行首），避免误匹配注释残留。
                let before_ok = pos == 0
                    || line[..pos]
                        .chars()
                        .last()
                        .map(|c| c.is_whitespace() || "|;&".contains(c))
                        .unwrap_or(true);
                if !before_ok {
                    continue;
                }
                let rest = &line[pos + cmd.len()..];
                // -y / --no-install-recommends 等其后参数同样可能是标志。
                for tok in
                    rest.split(|c: char| c.is_whitespace() || c == '|' || c == '&' || c == ';')
                {
                    if is_pkg_token(tok) {
                        packages.insert(tok.to_string());
                    }
                }
            }
        }

        // 2) 写文件：echo ... > / tee / sed -i 后面的路径；形如 `>> "$ENVF"` 用引号变量。
        if line.contains(">>") || line.contains('>') || line.contains("tee ") {
            // 抽取重定向右侧的 token（含 $VAR 形式）。
            let mut hit = false;
            for (i, _) in line.match_indices('>') {
                let rhs = &line[i + 1..];
                let mut it = rhs.split_whitespace();
                if let Some(t) = it.next() {
                    let t = t.trim_matches(|c: char| c == '"' || c == '\'' || c == ')');
                    let expanded = expand_vars(t, &vars).trim_end_matches(';').to_string();
                    // `2>/dev/null` 是错误输出丢弃，不是配置写入——过滤噪音。
                    if expanded.starts_with('/')
                        && expanded != "/dev/null"
                        && expanded != "/dev/zero"
                    {
                        writes.insert(expanded);
                        hit = true;
                    }
                }
            }
            if let Some(pos) = line.find("tee ") {
                let t = line[pos + 4..].split_whitespace().next().unwrap_or("");
                let t = t.trim_matches(|c: char| c == '"' || c == '\'' || c == ')');
                let expanded = expand_vars(t, &vars).trim_end_matches(';').to_string();
                if expanded.starts_with('/') && expanded != "/dev/null" && expanded != "/dev/zero" {
                    writes.insert(expanded);
                    hit = true;
                }
            }
            let _ = hit;
        }

        // 3) 配置改动：sed -i 与显式 env 赋值（KEY=value 大写）。
        if line.contains("sed -i") {
            configs.insert("sed -i 原地改配置".to_string());
        }
        for tok in line.split_whitespace() {
            if let Some(eq) = tok.find('=') {
                let key = &tok[..eq];
                if !key.is_empty()
                    && key.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
                    && !key.starts_with('_')
                {
                    configs.insert(format!("设置 {} 环境变量", key));
                }
            }
        }
    }

    let mut config_changes: Vec<String> = configs.into_iter().collect();
    config_changes.sort();

    RecipePlan {
        recipe_id: recipe_id.to_string(),
        recipe_name: recipe_name.to_string(),
        packages: packages.into_iter().collect(),
        write_targets: writes.into_iter().collect(),
        config_changes,
        sha256: hex(&crate::crypto::sha256(script.as_bytes())),
        lines: script.lines().count(),
        gated,
    }
}

/// 从配方索引生成某配方的预览（不执行、不落盘）。
pub fn plan_recipe(idx: &RecipeIndex, id: &str) -> ProotResult<RecipePlan> {
    let r = idx.find(id)?;
    let script = idx.script_content(id)?;
    Ok(analyze(
        &r.id,
        &r.name,
        &script,
        r.fan_only || !r.requires.is_empty(),
    ))
}

impl RecipePlan {
    /// 渲染成人读的 dry-run 报告。
    pub fn render(&self) -> String {
        let mut out = format!(
            "# 配方 dry-run 预览（静态分析，未执行）\n\n\
             配方：{}（{}）\n\
             脚本：{} 行，SHA-256 {}\n",
            self.recipe_id, self.recipe_name, self.lines, self.sha256
        );
        if self.gated {
            out.push_str("门禁：需先解锁（fan/redeem）才能 apply\n");
        }
        if self.packages.is_empty() {
            out.push_str(
                "\n将安装包：静态分析未识别到显式 pkginstall/apt/apk（脚本可能用封装或条件分支）\n",
            );
        } else {
            out.push_str(&format!("\n将安装包（{}）：\n", self.packages.len()));
            for p in &self.packages {
                out.push_str(&format!("  + {}\n", p));
            }
        }
        if !self.write_targets.is_empty() {
            out.push_str(&format!("\n写文件（{}）：\n", self.write_targets.len()));
            for w in &self.write_targets {
                out.push_str(&format!("  ~ {}\n", w));
            }
        }
        if !self.config_changes.is_empty() {
            out.push_str(&format!("\n配置改动（{}）：\n", self.config_changes.len()));
            for c in &self.config_changes {
                out.push_str(&format!("  * {}\n", c));
            }
        }
        out.push_str("\n提示：静态推测，实际改动以容器内执行为准；装桌面/改配置前建议先 `snapshot create`。\n");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_packages_and_dedups() {
        let script = r#"
pkginstall xfce4 terminal
pkginstall xfce4 || true
apk add chromium firefox
apt-get install -y curl
"#;
        let p = analyze("desktop", "桌面", script, false);
        assert!(p.packages.contains(&"xfce4".to_string()));
        assert!(p.packages.contains(&"terminal".to_string()));
        assert!(p.packages.contains(&"chromium".to_string()));
        assert!(p.packages.contains(&"curl".to_string()));
        assert!(!p.packages.contains(&"-y".to_string()));
        assert!(!p.packages.contains(&"||".to_string()));
        assert_eq!(p.packages.iter().filter(|x| *x == "xfce4").count(), 1);
    }

    #[test]
    fn extracts_writes_and_configs() {
        let script = r#"
ENVF=/etc/mox-proot/env
echo "DISPLAY=:2" >> "$ENVF"
sed -i "/^X=/d" "$ENVF"
some | tee /etc/mox-proot/marker
"#;
        let p = analyze("x", "X", script, false);
        assert!(p.write_targets.contains(&"/etc/mox-proot/env".to_string()));
        assert!(p
            .write_targets
            .contains(&"/etc/mox-proot/marker".to_string()));
        assert!(p.config_changes.iter().any(|c| c.contains("sed -i")));
        assert!(p.config_changes.iter().any(|c| c.contains("ENVF")));
    }

    #[test]
    fn sha256_is_stable_and_hex() {
        let a = analyze("x", "X", "pkginstall vim\n", false);
        let b = analyze("x", "X", "pkginstall vim\n", false);
        assert_eq!(a.sha256, b.sha256);
        assert_eq!(a.sha256.len(), 64);
        assert!(a.sha256.bytes().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn render_includes_all_sections() {
        let p = analyze(
            "desktop",
            "桌面",
            "pkginstall vim\necho hi > /etc/x\n",
            true,
        );
        let s = p.render();
        assert!(s.contains("未执行"));
        assert!(s.contains("将安装包"));
        assert!(s.contains("写文件"));
        assert!(s.contains("SHA-256"));
        assert!(s.contains("门禁"));
    }
}
