use {
    std::{
        cell::RefCell,
        ops::Deref,
        ops::DerefMut,
        rc::Rc,
    },
    crate::{
        makepad_math::{DVec2,dvec2},
        makepad_platform::{
            DrawEvent,
            UiSignal,
            Area,
            DrawListId,
            WindowId,
            PassId,
            Pass,
            CxPassParent,
            CxPassRect,
            Cx
        },
        nav::CxNavTreeRc,
        icon_atlas::CxIconAtlasRc,
        draw_list_2d::DrawList2d,
        text::{loader::FontFamilyDefinition, fonts::Fonts, layouter},
    },
    rustybuzz::UnicodeBuffer,
};

// Retained layers may be replayed without running DrawText again. Publish
// finished pixels to their textures and repaint their passes directly.
pub(crate) fn publish_glyphs(cx: &mut Cx) {
    if !UiSignal::current().includes(UiSignal::GLYPHS) {
        return;
    }
    let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
    let mut fonts = fonts.borrow_mut();
    if !fonts.rasterizer().borrow_mut().has_ready() {
        return;
    }
    fonts.retire_atlas_pages();
    fonts.rasterizer().borrow_mut().commit_ready(cx, false, Some(&fonts));
    fonts.prepare_textures(cx);
}

pub struct PassStackItem {
    pub pass_id: PassId,
    dpi_factor: f64,
    draw_list_stack_len: usize,
    //turtles_len: usize
}


pub struct CxDraw<'a> {
    pub cx: &'a mut Cx,
    pub draw_event: &'a DrawEvent,
    pub (crate) pass_stack: Vec<PassStackItem>,
    pub draw_list_stack: Vec<DrawListId>,
    pub fonts: Rc<RefCell<Fonts>>,
    pub icon_atlas_rc: CxIconAtlasRc,
    pub nav_tree_rc: CxNavTreeRc,
    pub rustybuzz_buffer: Option<UnicodeBuffer>, 
}

impl<'a> Deref for CxDraw<'a> {type Target = Cx; fn deref(&self) -> &Self::Target {self.cx}}
impl<'a> DerefMut for CxDraw<'a> {fn deref_mut(&mut self) -> &mut Self::Target {self.cx}}

impl<'a> Drop for CxDraw<'a> {
    fn drop(&mut self) {
        let mut fonts = self.fonts.borrow_mut();
        fonts.rasterizer().borrow_mut().commit_ready(self.cx, true, Some(&fonts));
        fonts.prepare_textures(self.cx);
        drop(fonts);
        self.draw_icon_atlas();
    }
}

impl<'a> CxDraw<'a> {
    pub fn new(cx: &'a mut Cx, draw_event: &'a DrawEvent) -> Self {
        Self::lazy_construct_fonts(cx);
        if !cfg!(target_arch = "wasm32") {
            cx.add_ui_signal_handler(publish_glyphs);
        }
        Self::lazy_construct_nav_tree(cx);
        Self::lazy_construct_icon_atlas(cx);
        cx.redraw_id += 1;
        let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
        fonts.borrow_mut().retire_atlas_pages();
        fonts.borrow().rasterizer().borrow_mut().begin_frame();
        let nav_tree_rc = cx.get_global::<CxNavTreeRc>().clone();
        let icon_atlas_rc = cx.get_global::<CxIconAtlasRc>().clone();
        Self{
            fonts,
            cx: cx,
            draw_event,
            pass_stack: Vec::new(),
            draw_list_stack: Vec::with_capacity(64),
            nav_tree_rc,
            icon_atlas_rc,
            rustybuzz_buffer: Some(UnicodeBuffer::new()),
        }
    }
}

impl<'a> CxDraw<'a>{
     
    pub fn lazy_construct_fonts(cx: &mut Cx) -> bool {
        if cx.has_global::<Rc<RefCell<Fonts>>>() {
            return false;
        }
        let mut fonts = Fonts::new(
            cx,
            layouter::Settings::default(),
        );
        fonts.define_font_family(0.into(), FontFamilyDefinition {
            font_ids: vec![]
        });
        cx.set_global(Rc::new(RefCell::new(fonts)));
        true
    }   
    
    pub fn get_current_window_id(&self)->Option<WindowId>{
        self.cx.get_pass_window_id(self.pass_stack.last().unwrap().pass_id)
    }
    
    pub fn current_dpi_factor(&self) -> f64 {
        self.pass_stack.last().unwrap().dpi_factor
    }
        
    pub fn inside_pass(&self) -> bool {
        self.pass_stack.len()>0
    }
        
    fn set_text_target(&self) {
        let dpi = self.pass_stack.last().and_then(|pass| {
            self.get_pass_window_id(pass.pass_id).map(|_| pass.dpi_factor as f32)
        });
        self.fonts.borrow().rasterizer().borrow_mut().set_draw_dpi(dpi);
    }

    pub fn make_child_pass(&mut self, pass: &Pass) {
        let pass_id = self.pass_stack.last().unwrap().pass_id;
        let cxpass = &mut self.passes[pass.pass_id()];
        cxpass.parent = CxPassParent::Pass(pass_id);
    }
        
    pub fn begin_pass(&mut self, pass: &Pass, dpi_override: Option<f64>) {
        let cxpass = &mut self.passes[pass.pass_id()];
        cxpass.main_draw_list_id = None;
        let dpi_factor = if let Some(dpi_override) = dpi_override {dpi_override}
        else {
            match cxpass.parent {
                CxPassParent::Window(window_id) => {
                    self.passes[pass.pass_id()].pass_rect = Some(CxPassRect::Size(self.windows[window_id].get_inner_size()));
                    self.get_delegated_dpi_factor(pass.pass_id())
                }
                CxPassParent::Pass(pass_id) => {
                    if let Some(parent) = self.passes.checked_index(pass_id) {
                        self.passes[pass.pass_id()].pass_rect = parent.pass_rect.clone();
                    }
                    self.get_delegated_dpi_factor(pass_id)
                }
                _ => {
                    1.0
                }
            }
        };
        self.passes[pass.pass_id()].dpi_factor = Some(dpi_factor);
                
        self.pass_stack.push(PassStackItem {
            dpi_factor,
            draw_list_stack_len: self.draw_list_stack.len(),
            //turtles_len: self.turtles.len(),
            pass_id: pass.pass_id()
        });
        self.set_text_target();
    }
        
    pub fn end_pass(&mut self, pass: &Pass) {
        let stack_item = self.pass_stack.pop().unwrap();
        self.set_text_target();
        if stack_item.pass_id != pass.pass_id() {
            panic!();
        }
                
        if self.draw_list_stack.len() != stack_item.draw_list_stack_len {
            panic!("Draw list stack disaligned, forgot an end_view(cx)");
        }
        let pass = &self.cx.passes[stack_item.pass_id];
        if matches!(pass.parent, CxPassParent::Pass(_)) {
            if let Some(root) = pass.main_draw_list_id {
                self.cx.draw_lists.index_capture(root);
            }
        }
        //if self.turtles.len() != stack_item.turtles_len {
        //    panic!("Turtle stack disaligned, forgot an end_turtle()");
        //}
    }
        
    pub fn set_pass_area(&mut self, pass: &Pass, area: Area) {
        self.passes[pass.pass_id()].pass_rect = Some(CxPassRect::Area(area));
    }
            
    pub fn set_pass_area_with_origin(&mut self, pass: &Pass, area: Area, origin:DVec2) {
        self.passes[pass.pass_id()].pass_rect = Some(CxPassRect::AreaOrigin(area, origin));
    }
            
    pub fn set_pass_shift_scale(&mut self, pass: &Pass, shift: DVec2, scale: DVec2) {
        self.passes[pass.pass_id()].view_shift = shift;
        self.passes[pass.pass_id()].view_scale = scale;
    }
        
    /*
    pub fn set_pass_scaled_area(&mut self, pass: &Pass, area: Area, scale:f64) {
        self.passes[pass.pass_id()].pass_rect = Some(CxPassRect::ScaledArea(area, scale));
    }   */
    
    pub fn current_pass_size(&self) -> DVec2 {
        self.cx.get_pass_rect(
            self.pass_stack.last().unwrap().pass_id, 
            self.current_dpi_factor()
        ).map(|v| v.size).unwrap_or(dvec2(0.0,0.0))
    }
        
    pub fn append_sub_draw_list(&mut self, draw_list_2d: &DrawList2d)  {
        let dl = self.cx.draw_lists.paint_mut(*self.draw_list_stack.last().unwrap());
        dl.append_sub_list(self.cx.redraw_id, draw_list_2d.id());
    }
    
    /*pub fn set_sweep_lock(&mut self, lock:Area){
        *self.overlay_sweep_lock.as_ref().unwrap().borrow_mut() = lock;
    }
    
    pub fn clear_sweep_lock(&mut self, lock:Area){
        let mut sweep_lock = self.overlay_sweep_lock.as_ref().unwrap().borrow_mut();
        if *sweep_lock == lock{
            *sweep_lock = Area::Empty
        }
    }*/
        
}