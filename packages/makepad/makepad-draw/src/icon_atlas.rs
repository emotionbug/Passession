pub use {
    std::{
        rc::Rc,
        sync::Arc,
        cell::RefCell,
        io::prelude::*,
        fs::File,
        collections::HashMap,
    },
    makepad_html::*,
    crate::{
        draw_list_2d::DrawListExt,
        shader::draw_trapezoid::DrawTrapezoidVector,
        makepad_platform::*,
        cx_draw::CxDraw,
        turtle::{Walk, Layout},
        draw_list_2d::{ManyInstances, DrawList2d, RedrawingApi},
        geometry::GeometryQuad2D,
        makepad_vector::trapezoidator::Trapezoidator,
        makepad_vector::geometry::{AffineTransformation, Transform, Vector, Point},
        makepad_vector::internal_iter::*,
        makepad_vector::path::{PathIterator, PathCommand},
    }
};

#[derive(Clone, Copy)]
pub struct CxIconSlot {
    pub t1: Vec2,
    pub t2: Vec2,
    page: usize,
}

#[derive(Clone)]
pub struct CxIconEntry {
    path_hash: CxIconPathHash,
    pos: DVec2,
    slot: CxIconSlot,
    args: CxIconArgs,
}

struct CxIconPathCommands {
    bounds: Rect,
    path: Vec<PathCommand>
}

impl<'a> InternalIterator for &CxIconPathCommands {
    type Item = PathCommand;
    fn for_each<F>(self, f: &mut F) -> bool
    where
    F: FnMut(PathCommand) -> bool,
    {
        for item in &self.path {
            if !f(item.clone()) {
                return false
            }
        }
        true
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub struct CxIconPathHash(LiveId);

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub struct CxIconEntryHash(LiveId);

#[derive(Default)]
pub struct CxIconAtlas {
    pages: Vec<IconPage>,
    raster: Option<DrawTrapezoidVector>,
    svg_deps: HashMap<String, CxIconPathHash>,
    paths: HashMap<CxIconPathHash, Vec<CxIconPathCommands>>,
    entries: HashMap<CxIconEntryHash, CxIconEntry>,
}

const ICON_SIZE: f64 = 2048.0;

struct IconPage {
    pass: Pass,
    list: DrawList2d,
    cursor: DVec2,
    row_height: f64,
    todo: Vec<CxIconEntryHash>,
    clear: bool,
}

impl IconPage {
    fn new(cx: &mut Cx) -> Self {
        let pass = Pass::new(cx);
        pass.set_size(cx, dvec2(ICON_SIZE, ICON_SIZE));
        let texture = Texture::new_with_format(cx, TextureFormat::RenderBGRAu8 {
            size: TextureSize::Auto, initial: true,
        });
        pass.add_color_texture(cx, &texture, PassClearColor::InitWith(Vec4::default()));
        Self {
            pass, list: DrawList2d::new(cx), cursor: DVec2::default(),
            row_height: 0., todo: Vec::new(), clear: true,
        }
    }

    fn texture<'a>(&self, cx: &'a Cx) -> &'a Texture {
        &cx.passes[self.pass.pass_id()].color_textures[0].texture
    }

    fn reserve(&mut self, size: DVec2) -> Option<DVec2> {
        let mut pos = self.cursor;
        if pos.x + size.x > ICON_SIZE {
            pos = dvec2(0., pos.y + self.row_height + 1.);
        }
        if pos.y + size.y > ICON_SIZE { return None; }
        if pos.x == 0. { self.row_height = 0.; }
        self.row_height = self.row_height.max(size.y);
        self.cursor = dvec2(pos.x + size.x + 1., pos.y);
        Some(pos)
    }
}

#[derive(Clone, Debug)]
pub struct CxIconArgs {
    pub linearize: f64,
    pub size: DVec2,
    pub translate: DVec2,
    pub subpixel: DVec2,
    pub scale: f64,
}

impl CxIconArgs {
    fn hash(&self) -> LiveId {
        LiveId::seeded()
            .bytes_append(&self.linearize.to_be_bytes())
            .bytes_append(&self.translate.x.to_be_bytes())
            .bytes_append(&self.translate.y.to_be_bytes())
            .bytes_append(&self.subpixel.x.to_be_bytes())
            .bytes_append(&self.subpixel.y.to_be_bytes())
            .bytes_append(&self.scale.to_be_bytes())
            .bytes_append(&self.size.x.to_be_bytes())
            .bytes_append(&self.size.y.to_be_bytes())
    }
}

impl CxIconAtlas {
    pub fn parse_and_cache_path(&mut self, path_hash: CxIconPathHash, path: &[u8]) -> Option<(CxIconPathHash, Rect)> {
        match parse_svg_path(path) {
            Ok(path) => {
                let mut min = dvec2(f64::INFINITY, f64::INFINITY);
                let mut max = dvec2(-f64::INFINITY, -f64::INFINITY);
                fn bound(p: &Point, min: &mut DVec2, max: &mut DVec2) {
                    if p.x < min.x {min.x = p.x}
                    if p.y < min.y {min.y = p.y}
                    if p.x > max.x {max.x = p.x}
                    if p.y > max.y {max.y = p.y}
                }
                for cmd in &path {
                    match cmd {
                        PathCommand::MoveTo(p) => {bound(p, &mut min, &mut max)},
                        PathCommand::LineTo(p) => {bound(p, &mut min, &mut max)},
                        PathCommand::ArcTo(e, r, _, _, _) => {
                            // TODO: this is pretty rough
                            bound(&Point{x: e.x + r.x, y: e.y + r.y}, &mut min, &mut max);
                            bound(&Point{x: e.x - r.x, y: e.y - r.y}, &mut min, &mut max);
                        },
                        PathCommand::QuadraticTo(p1, p) => {
                            bound(p1, &mut min, &mut max);
                            bound(p, &mut min, &mut max);
                        },
                        PathCommand::CubicTo(p1, p2, p) => {
                            bound(p1, &mut min, &mut max);
                            bound(p2, &mut min, &mut max);
                            bound(p, &mut min, &mut max);
                        },
                        PathCommand::Close => ()
                    }
                }
                let bounds = Rect {pos: min, size: max - min};
                if !min.x.is_finite() || !min.y.is_finite() || !bounds.size.x.is_finite() || !bounds.size.y.is_finite() {
                    return None;
                }
                if let Some( foundpath) = self.paths.get_mut(&path_hash) {
                    foundpath.push(CxIconPathCommands {
                        bounds,
                        path
                    })
                }
                else
                {


                    self.paths.insert(path_hash,vec![ CxIconPathCommands {
                        bounds,
                        path
                    }]);
                }
                return Some((path_hash, bounds));
            }
            Err(e) => {
                log!("Error in SVG Path {}", e);
                return None
            }
        }
    }
   

    pub fn get_icon_bounds(&mut self, cx: &Cx, path_str: &Arc<String>, svg_dep: &Arc<String>) -> Option<(CxIconPathHash, Rect)> {
        if svg_dep.len() != 0 {
            // alright so. lets see if we have a path hash
            if let Some(path_hash) = self.svg_deps.get(svg_dep.as_str()) {
                if let Some(path) = self.paths.get(&path_hash) {
                    let mut bounds:Rect = path[0].bounds;
                    for i in 1..path.len(){
                        bounds = bounds.hull(path[i].bounds);
                    }
                    return Some((*path_hash, bounds))
                }
                return None
            }
            let path_hash = CxIconPathHash(LiveId(self.svg_deps.len() as u64));
            self.svg_deps.insert(svg_dep.as_str().to_string(), path_hash);
            // lets parse the path range out of the svg file
            match cx.get_dependency(svg_dep.as_str()) {
                Ok(data)=>{        

                    let mut errors = Some(Vec::new());
                    let svg_string = std::str::from_utf8(&data).ok()?;
                    let  doc = parse_html(svg_string, &mut errors, InternLiveId::No);

                    if errors.as_ref().unwrap().len()>0{
                        log!("SVG parser returned errors {:?}", errors)
                    }
                    let mut node = doc.new_walker();
                    
                    while !node.done(){
                        match node.open_tag_lc() 
                        {
                            some_id!(g)=>{
                                // do something with clipping/transform groups here.
                            }                            
                            some_id!(path)=>{
                                if let Some(path) = node.find_attr_lc(live_id!(d)) {
                                    self.parse_and_cache_path(path_hash, path.as_bytes());
                                }
                                                        }         
                                                            
                            _=>()
                        }
                        match node.close_tag_lc() 
                        {
                            some_id!(g)=>
                            {
                                
                            }
                            _=>()
                        }
                        node.walk();
                    }
                    
                   
                    if let Some(path) = self.paths.get(&path_hash) {
                        let mut bounds:Rect = path[0].bounds;             
                        for i in 1..path.len(){
                            bounds = bounds.hull(path[i].bounds);
                        }
                        return Some((path_hash, bounds));              
                    }

                    error!("No SVG path tag found in svg file {}",path_str);
                    return None
                    
                }
                Err(_err)=>{
                    error!("Error in SVG file {}: {}",path_str, _err);
                    return None
                }
            }
        }
        if path_str.len() == 0 {
            return None
        }
        // A released Arc's address can be reused for a different provider.
        let path_hash = CxIconPathHash(LiveId::seeded().bytes_append(path_str.as_bytes()));
        if let Some(path) = self.paths.get(&path_hash) {
            let mut bounds:Rect = path[0].bounds;
            for i in 1..path.len(){
                bounds = bounds.hull(path[i].bounds);
            }
            return Some((path_hash,bounds))
        }
        self.parse_and_cache_path(path_hash, path_str.as_str().as_bytes())
    }
    
    pub(crate) fn get_icon_slot(&mut self, cx: &mut Cx, args: CxIconArgs,
        path_hash: CxIconPathHash) -> Option<CxIconSlot> {
        let size = args.size;
        if !(size.x > 0. && size.y > 0. && size.x <= ICON_SIZE && size.y <= ICON_SIZE
            && args.scale.is_finite() && args.scale > 0.) { return None; }
        let key = CxIconEntryHash(path_hash.0.id_append(args.hash()));
        if let Some(entry) = self.entries.get(&key) {
            return Some(entry.slot);
        }
        let (page, pos) = self.reserve(cx, size);
        let slot = CxIconSlot {
            page, t1: (pos / ICON_SIZE).into(), t2: ((pos + size) / ICON_SIZE).into(),
        };
        self.entries.insert(key, CxIconEntry { path_hash, slot, pos, args });
        self.pages[page].todo.push(key);
        Some(slot)
    }

    fn reserve(&mut self, cx: &mut Cx, size: DVec2) -> (usize, DVec2) {
        for (i, page) in self.pages.iter_mut().enumerate().rev() {
            if let Some(pos) = page.reserve(size) { return (i, pos); }
        }
        // Only recycle a page when the pass itself is its last owner. A
        // retained draw list may reference old UVs for many more frames.
        for (i, page) in self.pages.iter_mut().enumerate() {
            if page.todo.is_empty() && page.texture(cx).is_unique() {
                self.entries.retain(|_, entry| entry.slot.page != i);
                page.cursor = DVec2::default();
                page.clear = true;
                return (i, page.reserve(size).unwrap());
            }
        }
        let mut page = IconPage::new(cx);
        let pos = page.reserve(size).unwrap();
        let index = self.pages.len();
        self.pages.push(page);
        (index, pos)
    }

    pub(crate) fn texture<'a>(&self, cx: &'a Cx, slot: CxIconSlot) -> &'a Texture {
        self.pages[slot.page].texture(cx)
    }

    pub fn reset_icon_atlas(&mut self) {
        self.entries.clear();
        self.pages.clear();
    }
}

#[derive(Clone)]
pub struct CxIconAtlasRc(pub Rc<RefCell<CxIconAtlas>>);

impl DrawTrapezoidVector {
    // atlas drawing function used by CxAfterDraw
    fn draw_vector(&mut self, entry: &CxIconEntry, path: &CxIconPathCommands, many: &mut ManyInstances) {
        let trapezoids = {
            let mut trapezoids = Vec::new();
            //log_str(&format!("Serializing char {} {} {} {}", glyphtc.tx1 , cx.fonts_atlas.texture_size.x ,todo.subpixel_x_fract ,atlas_page.dpi_factor));
            let trapezoidate = self.trapezoidator.trapezoidate(
                path.map({
                    //log!("{:?} {:?}", entry.args, entry.pos);
                    move | cmd | {
                        let cmd = cmd.transform(
                            &AffineTransformation::identity()
                                .translate(Vector::new(entry.args.translate.x, entry.args.translate.y))
                                .uniform_scale(entry.args.scale)
                                .translate(Vector::new(entry.pos.x + entry.args.subpixel.x, entry.pos.y + entry.args.subpixel.y))
                        );
                        cmd
                    }
                }).linearize(entry.args.linearize)
            );
            if let Some(trapezoidate) = trapezoidate {
                trapezoids.extend_from_internal_iter(
                    trapezoidate
                );
            }
            trapezoids
        };
        
        for trapezoid in trapezoids {
            self.a_xs = Vec2 {x: trapezoid.xs[0], y: trapezoid.xs[1]};
            self.a_ys = Vec4 {x: trapezoid.ys[0], y: trapezoid.ys[1], z: trapezoid.ys[2], w: trapezoid.ys[3]};
            self.chan = 0.0 as f32;
            many.instances.extend_from_slice(self.draw_vars.as_slice());
        }
    }
}

impl<'a> CxDraw<'a> {
    pub fn lazy_construct_icon_atlas(cx: &mut Cx) {
        if !cx.has_global::<CxIconAtlasRc>() {
            cx.set_global(CxIconAtlasRc(Rc::new(RefCell::new(CxIconAtlas::default()))));
        }
    }

    pub fn reset_icon_atlas(cx: &mut Cx) {
        if cx.has_global::<CxIconAtlasRc>() {
            cx.get_global::<CxIconAtlasRc>().0.borrow_mut().reset_icon_atlas();
        }
    }

    pub fn draw_icon_atlas(&mut self) {
        let atlas_rc = self.icon_atlas_rc.clone();
        let mut atlas = atlas_rc.0.borrow_mut();
        let CxIconAtlas { pages, entries, paths, raster, .. } = &mut *atlas;
        for page in pages.iter_mut().filter(|p| !p.todo.is_empty()) {
            let raster = raster.get_or_insert_with(|| DrawTrapezoidVector::new_local(self.cx));
            self.begin_pass(&page.pass, None);
            let target = &mut self.cx.passes[page.pass.pass_id()].color_textures[0];
            target.clear_color = if std::mem::take(&mut page.clear) {
                PassClearColor::ClearWith(Vec4::default())
            } else {
                PassClearColor::InitWith(Vec4::default())
            };
            page.list.begin_always(self);
            if let Some(mut many) = self.begin_many_instances(&raster.draw_vars) {
                for key in page.todo.drain(..) {
                    let entry = &entries[&key];
                    for path in &paths[&entry.path_hash] {
                        raster.draw_vector(entry, path, &mut many);
                    }
                }
                self.end_many_instances(many);
            }
            page.list.end(self);
            self.end_pass(&page.pass);
        }
    }
}

#[test]
fn retained_icon_uvs_survive_overflow_and_context_loss_requeues_work() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    let mut atlas = CxIconAtlas::default();
    let args = CxIconArgs {
        linearize: 0.5, size: dvec2(ICON_SIZE, ICON_SIZE),
        translate: DVec2::default(), subpixel: DVec2::default(), scale: 1.,
    };
    let put = |cx: &mut Cx, atlas: &mut CxIconAtlas, id| {
        atlas.get_icon_slot(cx, args.clone(), CxIconPathHash(LiveId(id))).unwrap()
    };
    let a = put(&mut cx, &mut atlas, 1);
    let retained = atlas.texture(&cx, a).clone();
    atlas.pages[a.page].todo.clear();
    let b = put(&mut cx, &mut atlas, 2);
    assert_ne!(atlas.texture(&cx, b), &retained);
    let original = put(&mut cx, &mut atlas, 1);
    assert_eq!(atlas.texture(&cx, original), &retained);
    assert_eq!(b.t2, vec2(1., 1.));
    drop(retained);
    let c = put(&mut cx, &mut atlas, 3);
    assert_eq!(c.page, a.page);
    atlas.reset_icon_atlas();
    let d = put(&mut cx, &mut atlas, 2);
    assert_eq!(atlas.pages[d.page].todo.len(), 1);
    assert_eq!(d.t1, vec2(0., 0.));
    let oversized = CxIconArgs { size: dvec2(ICON_SIZE + 1., 16.), ..args };
    assert!(atlas.get_icon_slot(&mut cx, oversized, CxIconPathHash(LiveId(4))).is_none());
}

pub fn parse_svg_path(path: &[u8]) -> Result<Vec<PathCommand>, String> {
    #[derive(Debug)]
    enum Cmd {
        Unknown,
        Move(bool),
        Hor(bool),
        Vert(bool),
        Line(bool),
        Arc(bool),
        Cubic(bool),
        CubicSmooth(bool),
        Quadratic(bool),
        Close
    }
    impl Default for Cmd {fn default() -> Self {Self::Unknown}}
    
    #[derive(Default)]
    struct ParseState {
        cmd: Cmd,
        expect_nums: usize,
        chain: bool,
        nums: [f64; 7],
        num_count: usize,
        last_pt: Point,
        first_pt: Point,
        last_ctl_pt: Option<Point>,
        out: Vec<PathCommand>,
        num_state: Option<NumState>
    }
    
    #[derive(Debug)]
    struct NumState {
        num: f64,
        mul: f64,
        has_dot: bool,
    }
    
    impl NumState {
        fn new_pos(v: f64) -> Self {Self {num: v, mul: 1.0, has_dot: false}}
        fn new_min() -> Self {Self {num: 0.0, mul: -1.0, has_dot: false}}
        fn finalize(self) -> f64 {self.num * self.mul}
        fn add_digit(&mut self, digit: f64) {
            self.num *= 10.0;
            self.num += digit;
            if self.has_dot {
                self.mul *= 0.1;
            }
        }
    }
    
    impl ParseState {
        fn next_cmd(&mut self, cmd: Cmd) -> Result<(), String> {
            self.finalize_cmd() ?;
            self.chain = false;
            self.expect_nums = match cmd {
                Cmd::Unknown => panic!(),
                Cmd::Move(_) => 2,
                Cmd::Hor(_) => 1,
                Cmd::Vert(_) => 1,
                Cmd::Line(_) => 2,
                Cmd::Cubic(_) => 6,
                Cmd::CubicSmooth(_) => 4,
                Cmd::Arc(_) => 7,
                Cmd::Quadratic(_) => 4,
                Cmd::Close => 0
            };
            self.cmd = cmd;
            Ok(())
        }
        
        fn add_min(&mut self) -> Result<(), String> {
            if self.num_state.is_some() {
                self.finalize_num();
            }
            if self.expect_nums == self.num_count {
                self.finalize_cmd() ?;
            }
            if self.expect_nums == 0 {
                return Err(format!("Unexpected minus"));
            }
            self.num_state = Some(NumState::new_min());
            Ok(())
        }
        
        fn add_digit(&mut self, digit: f64) -> Result<(), String> {
            if let Some(num_state) = &mut self.num_state {
                num_state.add_digit(digit);
            }
            else {
                if self.expect_nums == self.num_count {
                    self.finalize_cmd() ?;
                }
                if self.expect_nums == 0 {
                    return Err(format!("Unexpected digit"));
                }
                self.num_state = Some(NumState::new_pos(digit))
            }
            Ok(())
        }
        
        fn add_dot(&mut self) -> Result<(), String> {
            if let Some(num_state) = &mut self.num_state {
                if num_state.has_dot {
                    self.finalize_num();
                    self.add_digit(0.0) ?;
                    self.add_dot() ?;
                    return Ok(());
                }
                num_state.has_dot = true;
            }
            else {
                self.add_digit(0.0) ?;
                self.add_dot() ?;
            }
            Ok(())
        }
        
        fn finalize_num(&mut self) {
            if let Some(num_state) = self.num_state.take() {
                self.nums[self.num_count] = num_state.finalize();
                self.num_count += 1;
            }
        }
        
        fn whitespace(&mut self) -> Result<(), String> {
            self.finalize_num();
            if self.expect_nums == self.num_count {
                self.finalize_cmd() ?;
            }
            Ok(())
        }
        
        fn finalize_cmd(&mut self) -> Result<(), String> {
            self.finalize_num();
            if self.chain && self.num_count == 0 {
                return Ok(())
            }
            if self.expect_nums != self.num_count {
                return Err(format!("SVG Path command {:?} expected {} points, got {}", self.cmd, self.expect_nums, self.num_count));
            }
            match self.cmd {
                Cmd::Unknown => (),
                Cmd::Move(abs) => {
                    self.last_ctl_pt = None;
                    if abs {
                        self.last_pt = Point {x: self.nums[0], y: self.nums[1]};
                    }
                    else {
                        self.last_pt += Vector {x: self.nums[0], y: self.nums[1]};
                    }
                    self.first_pt = self.last_pt;
                    self.out.push(PathCommand::MoveTo(self.last_pt));
                },
                Cmd::Hor(abs) => {
                    self.last_ctl_pt = None;
                    if abs {
                        self.last_pt = Point {x: self.nums[0], y: self.last_pt.y};
                    }
                    else {
                        self.last_pt += Vector {x: self.nums[0], y: 0.0};
                    }
                    self.out.push(PathCommand::LineTo(self.last_pt));
                }
                Cmd::Vert(abs) => {
                    self.last_ctl_pt = None;
                    if abs {
                        self.last_pt = Point {x: self.last_pt.x, y: self.nums[0]};
                    }
                    else {
                        self.last_pt += Vector {x: 0.0, y: self.nums[0]};
                    }
                    self.out.push(PathCommand::LineTo(self.last_pt));
                }
                Cmd::Line(abs) => {
                    self.last_ctl_pt = None;
                    if abs {
                        self.last_pt = Point {x: self.nums[0], y: self.nums[1]};
                    }
                    else {
                        self.last_pt += Vector {x: self.nums[0], y: self.nums[1]};
                    }
                    self.out.push(PathCommand::LineTo(self.last_pt));
                },
                Cmd::Cubic(abs) => {
                    if abs {
                        self.last_pt = Point {x: self.nums[4], y: self.nums[5]};
                        self.out.push(PathCommand::CubicTo(
                            Point {x: self.nums[0], y: self.nums[1]},
                            Point {x: self.nums[2], y: self.nums[3]},
                            self.last_pt,
                        ));
                        self.last_ctl_pt = Some(Point {x: self.nums[2], y: self.nums[3]});
                    } else {
                        self.out.push(PathCommand::CubicTo(
                            self.last_pt + Vector {x: self.nums[0], y: self.nums[1]},
                            self.last_pt + Vector {x: self.nums[2], y: self.nums[3]},
                            self.last_pt + Vector {x: self.nums[4], y: self.nums[5]},
                        ));
                        self.last_ctl_pt = Some(
                            self.last_pt + Vector {x: self.nums[2], y: self.nums[3]});
                        self.last_pt += Vector {x: self.nums[4], y: self.nums[5]};
                    }
                },
                Cmd::CubicSmooth(abs) => {
                    // Calculate absolute x1, y1 for control point 1
                    let a_cp1 = if self.last_ctl_pt.is_none() {
                        self.last_pt
                    } else {
                        self.last_pt + (self.last_pt - self.last_ctl_pt.unwrap())
                    };

                    // Transform s command into c command
                    let mut tmp = [0.0; 4];
                    tmp.copy_from_slice(&self.nums[0..4]);
                    self.nums[2..6].copy_from_slice(&tmp);

                    if abs {
                        self.nums[0..2].copy_from_slice(&[a_cp1.x, a_cp1.y]);
                        self.last_pt = Point {x: self.nums[4], y: self.nums[5]};
                        self.out.push(PathCommand::CubicTo(
                            Point {x: self.nums[0], y: self.nums[1]},
                            Point {x: self.nums[2], y: self.nums[3]},
                            self.last_pt,
                        ));
                        self.last_ctl_pt = Some(Point {x: self.nums[2], y: self.nums[3]});
                    } else {
                        let r_cp1 = a_cp1 - self.last_pt;
                        self.nums[0..2].copy_from_slice(&[r_cp1.x, r_cp1.y]);
                        self.out.push(PathCommand::CubicTo(
                            self.last_pt + Vector {x: self.nums[0], y: self.nums[1]},
                            self.last_pt + Vector {x: self.nums[2], y: self.nums[3]},
                            self.last_pt + Vector {x: self.nums[4], y: self.nums[5]},
                        ));
                        self.last_ctl_pt = Some(
                            self.last_pt + Vector {x: self.nums[2], y: self.nums[3]});
                        self.last_pt += Vector {x: self.nums[4], y: self.nums[5]};
                    }
                },
                Cmd::Arc(abs) => {
                    if abs {
                        self.last_pt = Point {x: self.nums[5], y: self.nums[6]};
                        self.out.push(PathCommand::ArcTo(
                            self.last_pt,
                            Point {x: self.nums[0], y: self.nums[1]},
                            self.nums[2],
                            self.nums[3] != 0.0,
                            self.nums[4] != 0.0,
                        ));
                    }
                    else {
                        self.out.push(PathCommand::ArcTo(
                            self.last_pt + Vector {x: self.nums[5], y: self.nums[6]},
                            Point {x: self.nums[0], y: self.nums[1]},
                            self.nums[2],
                            self.nums[3] != 0.0,
                            self.nums[4] != 0.0,
                        ));
                        self.last_pt += Vector {x: self.nums[5], y: self.nums[6]};
                    }
                },
                Cmd::Quadratic(abs) => {
                    if abs {
                        self.last_pt = Point {x: self.nums[2], y: self.nums[3]};
                        self.out.push(PathCommand::QuadraticTo(
                            Point {x: self.nums[0], y: self.nums[1]},
                            self.last_pt
                        ));
                    }
                    else {
                        self.out.push(PathCommand::QuadraticTo(
                            self.last_pt + Vector {x: self.nums[0], y: self.nums[1]},
                            self.last_pt + Vector {x: self.nums[2], y: self.nums[3]},
                        ));
                        self.last_pt += Vector {x: self.nums[2], y: self.nums[3]};
                    }
                }
                Cmd::Close => {
                    self.last_pt = self.first_pt;
                    self.out.push(PathCommand::Close);
                }
            }
            self.num_count = 0;
            self.chain = true;
            Ok(())
        }
    }
    
    let mut state = ParseState::default();
    
    for i in 0..path.len() {
        match path[i] {
            b'M' => state.next_cmd(Cmd::Move(true)) ?,
            b'm' => state.next_cmd(Cmd::Move(false)) ?,
            b'Q' => state.next_cmd(Cmd::Quadratic(true)) ?,
            b'q' => state.next_cmd(Cmd::Quadratic(false)) ?,
            b'C' => state.next_cmd(Cmd::Cubic(true)) ?,
            b'c' => state.next_cmd(Cmd::Cubic(false)) ?,
            b'S' => state.next_cmd(Cmd::CubicSmooth(true)) ?,
            b's' => state.next_cmd(Cmd::CubicSmooth(false)) ?,
            b'H' => state.next_cmd(Cmd::Hor(true)) ?,
            b'h' => state.next_cmd(Cmd::Hor(false)) ?,
            b'V' => state.next_cmd(Cmd::Vert(true)) ?,
            b'v' => state.next_cmd(Cmd::Vert(false)) ?,
            b'L' => state.next_cmd(Cmd::Line(true)) ?,
            b'l' => state.next_cmd(Cmd::Line(false)) ?,
            b'A' => state.next_cmd(Cmd::Arc(true)) ?,
            b'a' => state.next_cmd(Cmd::Arc(false)) ?,
            b'Z' | b'z' => state.next_cmd(Cmd::Close) ?,
            b'-' => state.add_min() ?,
            b'0'..=b'9' => state.add_digit((path[i] - b'0') as f64) ?,
            b'.' => state.add_dot() ?,
            b',' | b' ' | b'\r' | b'\n' | b'\t' => state.whitespace() ?,
            x => {
                return Err(format!("Unexpected character {} - {}", x, x as char))
            }
        }
    }
    state.finalize_cmd() ?;
    
    Ok(state.out)
}
