//! 配方分享短码 / 可复制命令（把配好的容器 + 配方分享给别人）。
//!
//! # 关于"复用官网 /go 短链"的核实
//! 建议里说"复用官网已有的 /go 短链"，但核实 `mox-site/go.js` 后确认：
//! `/go` 是 **GitHub/Gitee 仓库导航页**（参数 `?r=仓库&p=路径` / `?u=URL`），
//! 并非内容短链系统，无法承载"配方 + 容器"的分享载荷。故不伪造 `/go` 链接。
//! 真正可落地的分享载体是本项目已有的两条能力：
//! 1. `mx:` 启动短链（[`crate::proot::links`]）：一行命令进容器；
//! 2. 可复制的组合命令：进容器 → 应用配方，粘贴即复现。
//!
//! 输出纯文本（默认构建无二维码依赖）；tui 构建的调用方可把 `share_text()`
//! 交给 `qrcode_term::render_uri` 画二维码——与 `device_code` 的降级口径一致。

use crate::proot::backend;
use crate::proot::recipe::RecipeIndex;
use crate::proot::{ProotError, ProotResult};

/// 生成一段可复制的分享文本（配方 + 目标发行版 → 三步复现命令）。
pub fn share_text(recipe_id: &str, distro_id: &str, idx: &RecipeIndex) -> ProotResult<String> {
    let r = idx.find(recipe_id)?;
    let mgr_id = crate::proot::distro::DistroManager::valid_id(distro_id);
    if !mgr_id {
        return Err(ProotError::InvalidArg(format!(
            "发行版 id 非法: {}",
            distro_id
        )));
    }
    let step_enter = format!("mox-proot-distro launch mx:{}", distro_id);
    let step_apply = format!("mox-proot-distro recipe apply {} {}", recipe_id, distro_id);
    let docs = backend::site_page("/docs.html");
    let go_page = backend::site_page("/go");
    let gated = if r.fan_only || !r.requires.is_empty() {
        "\n注意：这是专属/付费配方，接收方需先解锁（mox fan redeem / mox redeem login）。\n"
    } else {
        ""
    };
    Ok(format!(
        "# 分享配方：{}（{}）\n\n\
         把下面三步依次粘贴，即可在你手机上复现：\n\n\
         1) 安装并进入容器：\n    {}\n\n\
         2) 应用配方（也可先看预览 `recipe plan {}`）：\n    {}\n\n\
         3) 容器内输入 `mox` 打开管理控制台。\n{}\n\
         文档：{}\n\
         仓库/镜像线路：{}\n",
        r.id, r.name, step_enter, recipe_id, step_apply, gated, docs, go_page
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idx() -> RecipeIndex {
        RecipeIndex::parse("[[recipe]]\nid = \"vnc\"\nname = \"VNC服务\"\ndescription = \"桌面\"\ntags = [\"桌面\"]\nscript = \"vnc.sh\"\n")
    }

    #[test]
    fn share_text_contains_copyable_commands() {
        let s = share_text("vnc", "ubuntu", &idx()).unwrap();
        assert!(s.contains("vnc"));
        assert!(s.contains("launch mx:ubuntu"));
        assert!(s.contains("recipe apply vnc ubuntu"));
        assert!(s.contains("recipe plan vnc"));
        assert!(s.contains("mox"));
        assert!(s.contains("mox-site.pages.dev"));
    }

    #[test]
    fn rejects_unknown_recipe_and_bad_distro() {
        assert!(share_text("no-such", "ubuntu", &idx()).is_err());
        assert!(share_text("vnc", "../evil", &idx()).is_err());
    }
}
