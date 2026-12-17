//! Resource probe: `mem gpu|text|engine`, then idles so memory can be read.
use ferrite_ui::view::{Theme, View};

fn main() {
    let what = std::env::args().nth(1).unwrap_or_default();
    let t = std::time::Instant::now();
    let mut keep: Vec<Box<dyn std::any::Any>> = Vec::new();
    if what == "gpu" || what == "text" {
        let mut canvas = ferrite_render::Canvas::offscreen(1800, 1100).unwrap();
        if what == "text" {
            let mut view = View::new(Theme::dark());
            view.resize(1200.0, 740.0);
            canvas.render(&view.scene(), 1.5);
        }
        keep.push(Box::new(canvas));
    }
    if what == "engine" {
        let rt = ferrite_engine::runtime().unwrap();
        let dir = std::env::temp_dir().join("ferrite-mem-probe");
        let mut cfg = ferrite_engine::SessionConfig::new(&dir);
        cfg.listen_port = 0;
        let session = ferrite_engine::Session::new(cfg, rt.handle().clone()).unwrap();
        keep.push(Box::new((rt, session)));
    }
    println!("{what}: ready in {:?}", t.elapsed());
    std::thread::sleep(std::time::Duration::from_secs(5));
}
