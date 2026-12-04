// 把窗口类图标以资源 ID 1 嵌进主程序：gpui 启动时正是从主模块加载这个 ID 的图标
// （任务栏、Alt+Tab 取的都是它），缺失时回落成系统默认的空白图标。
// 图标文件在包目录之外，cargo 默认的变更扫描覆盖不到，所以显式声明重跑条件。
fn main() {
    println!("cargo:rerun-if-changed=resources/icon.rc");
    println!("cargo:rerun-if-changed=../../assets/shadowsocks.ico");
    embed_resource::compile("resources/icon.rc", embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
