//! Metal Shading Language generation for the Direct3D 8 pipeline.
//!
//! A program is generated from a `ProgramKey`: the vertex stage is either
//! the fixed-function transform/lighting/texgen pipeline described by a
//! `FixedVertexKey` or a translated vs.1.x shader, and the fragment stage
//! is always the fixed-function texture-stage cascade (`FragmentKey`).
//! Keys capture only what changes the generated code; values such as
//! matrices, colours and fog distances are uniforms (`VsU`, `FsU`).
//!
//! Conventions shared with `device.rs`:
//! - vertex buffer `i` (stream `i`) is Metal buffer `i`; vertex uniforms are
//!   buffer `VS_UNIFORM_BUFFER`, vs.1.x constants buffer `VS_CONST_BUFFER`;
//! - fixed-function inputs use the D3D declaration register numbers
//!   (`D3DVSDE_*`) as attribute indices;
//! - fragment uniforms are buffer 0, stage `s` samples texture/sampler `s`.

use std::fmt::Write;

use super::types::{CMP_ALWAYS, CMP_EQUAL, CMP_GREATER, CMP_GREATEREQUAL, CMP_LESS, CMP_LESSEQUAL, CMP_NEVER, CMP_NOTEQUAL, FOG_EXP, FOG_EXP2, FOG_LINEAR, FOG_NONE, MCS_COLOR1, MCS_COLOR2, ta, top};

pub const VS_UNIFORM_BUFFER: u64 = 16;
pub const VS_CONST_BUFFER: u64 = 17;
pub const MAX_STAGES: usize = 8;
pub const MAX_LIGHTS: usize = 8;

/// Fixed-function input registers (`D3DVSDE_*`).
pub const REG_POSITION: u32 = 0;
pub const REG_BLENDWEIGHT: u32 = 1;
pub const REG_NORMAL: u32 = 3;
pub const REG_PSIZE: u32 = 4;
pub const REG_DIFFUSE: u32 = 5;
pub const REG_SPECULAR: u32 = 6;
pub const REG_TEXCOORD0: u32 = 7;

/// Indices into the vertex uniform array (`float4 u[]`).
pub mod vsu {
    pub const WORLD_VIEW: usize = 0;
    pub const PROJECTION: usize = 4;
    pub const WVP: usize = 8;
    pub const NORMAL_MATRIX: usize = 12;
    pub const MAT_DIFFUSE: usize = 16;
    pub const MAT_AMBIENT: usize = 17;
    pub const MAT_SPECULAR: usize = 18;
    pub const MAT_EMISSIVE: usize = 19;
    /// (power, fog start, fog end, fog density)
    pub const MISC: usize = 20;
    pub const AMBIENT: usize = 21;
    /// (x, y, width, height) of the viewport in pixels.
    pub const VIEWPORT: usize = 22;
    /// (z bias in depth units, point size, point size min, point size max)
    pub const POINT: usize = 23;
    /// (scale A, scale B, scale C, min z of the viewport)
    pub const POINT_SCALE: usize = 24;
    /// (max z of the viewport, 0, 0, 0)
    pub const DEPTH_RANGE: usize = 25;
    pub const TEX_MATRIX: usize = 26;
    pub const LIGHTS: usize = TEX_MATRIX + 4 * super::MAX_STAGES;
    /// Float4s per light: diffuse, specular, ambient, position+range,
    /// direction+falloff, attenuation, spot cosines.
    pub const LIGHT_STRIDE: usize = 7;
    pub const COUNT: usize = LIGHTS + LIGHT_STRIDE * super::MAX_LIGHTS;
}

/// Indices into the fragment uniform array (`float4 f[]`).
pub mod fsu {
    pub const TFACTOR: usize = 0;
    pub const FOG_COLOR: usize = 1;
    /// (alpha reference 0..255, fog start, fog end, fog density)
    pub const MISC: usize = 2;
    /// Per stage: bump matrix (00, 01, 10, 11).
    pub const BUMP_MATRIX: usize = 3;
    /// Per stage: (luminance scale, luminance offset, mip LOD bias, 0).
    pub const STAGE_MISC: usize = BUMP_MATRIX + super::MAX_STAGES;
    pub const COUNT: usize = STAGE_MISC + super::MAX_STAGES;
}

/// How a stage's texture coordinates are produced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TexCoordKey {
    /// Vertex texture coordinate set (`TEXCOORDINDEX` low bits).
    pub index: u8,
    /// `D3DTSS_TCI_*` >> 16.
    pub generate: u8,
    /// Components of the input set (1..4; 0 when absent).
    pub input_dims: u8,
    /// `TEXTURETRANSFORMFLAGS` count (0 = no transform).
    pub transform_count: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct FixedVertexKey {
    /// Position is `XYZRHW` (already in screen space).
    pub pretransformed: bool,
    pub has_normal: bool,
    pub has_diffuse: bool,
    pub has_specular: bool,
    pub has_psize: bool,
    pub lighting: bool,
    /// `D3DLIGHTTYPE` per enabled light, in order.
    pub lights: Vec<u8>,
    pub normalize_normals: bool,
    pub local_viewer: bool,
    pub specular: bool,
    /// Resolved material sources (`D3DMCS_*`) for diffuse, specular,
    /// ambient and emissive.
    pub material_sources: [u8; 4],
    /// Vertex fog mode (`D3DFOGMODE`), 0 when per-vertex fog is off.
    pub vertex_fog: u8,
    pub range_fog: bool,
    pub tex: [TexCoordKey; MAX_STAGES],
    pub point_scale: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum VertexProgram {
    Fixed(FixedVertexKey),
    /// A translated vs.1.x shader body and its vertex fog mode.
    Shader { body: ShaderBody, vertex_fog: u8 },
}

/// Translated shader text, compared and hashed by a unique id.
#[derive(Clone, Debug)]
pub struct ShaderBody {
    pub id: u64,
    pub text: std::sync::Arc<str>,
}

impl PartialEq for ShaderBody {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for ShaderBody {}

impl std::hash::Hash for ShaderBody {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

/// What a stage samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TexKind {
    #[default]
    None,
    Tex2D,
    Cube,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct StageKey {
    pub color_op: u8,
    pub color_args: [u8; 3],
    pub alpha_op: u8,
    pub alpha_args: [u8; 3],
    pub result_temp: bool,
    pub texture: TexKind,
    pub projected: bool,
    /// Number of texture coordinate components used for projection.
    pub projected_count: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct FragmentKey {
    pub stages: Vec<StageKey>,
    pub specular_add: bool,
    pub fog_enable: bool,
    /// Pixel fog mode (`D3DFOGMODE`), 0 for vertex fog.
    pub table_fog: u8,
    /// `D3DCMPFUNC` of the alpha test, `CMP_ALWAYS` when disabled.
    pub alpha_func: u8,
    pub flat: bool,
    pub point_sprite: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProgramKey {
    /// Bit `r` set when vertex input register `r` is provided.
    pub inputs: u32,
    pub vertex: VertexProgram,
    pub fragment: FragmentKey,
}

const PRELUDE: &str = r#"#include <metal_stdlib>
using namespace metal;

static float4 mul_rows(float4 v, constant float4* m) {
    return v.x * m[0] + v.y * m[1] + v.z * m[2] + v.w * m[3];
}
static float3 mul_rows3(float3 v, constant float4* m) {
    return v.x * m[0].xyz + v.y * m[1].xyz + v.z * m[2].xyz;
}
// vs.1.x `lit`.
static float4 lit_d3d(float4 s) {
    float4 d = float4(1.0, 0.0, 0.0, 1.0);
    if (s.x > 0.0) {
        d.y = s.x;
        float p = clamp(s.w, -128.0, 128.0);
        d.z = s.y > 0.0 ? pow(s.y, p) : 0.0;
    }
    return d;
}
// vs.1.x `logp`.
static float4 log_d3d(float s) {
    float a = abs(s);
    if (a == 0.0) return float4(-INFINITY, 1.0, -INFINITY, 1.0);
    float e = floor(log2(a));
    return float4(e, a / exp2(e), log2(a), 1.0);
}
"#;

/// The shared vertex-to-fragment interface.
fn varyings(flat: bool) -> String {
    let interp = if flat { " [[flat]]" } else { "" };
    let mut s = String::from("struct V2F {\n    float4 position [[position]];\n    float point_size [[point_size]];\n");
    let _ = writeln!(s, "    float4 d0{interp};\n    float4 d1{interp};");
    for i in 0..MAX_STAGES {
        let _ = writeln!(s, "    float4 t{i};");
    }
    s.push_str("    float fog;\n    float depth;\n};\n");
    s
}

fn inputs_struct(inputs: u32) -> String {
    let mut s = String::from("struct VIn {\n");
    for r in 0..32 {
        if inputs & (1 << r) != 0 {
            let _ = writeln!(s, "    float4 v{r} [[attribute({r})]];");
        }
    }
    if inputs == 0 {
        s.push_str("    float4 v0 [[attribute(0)]];\n");
    }
    s.push_str("};\n");
    s
}

/// Generates the complete MSL source of a program: functions `vs_main`
/// and `fs_main`.
pub fn generate(key: &ProgramKey) -> String {
    let mut s = String::from(PRELUDE);
    s.push_str(&varyings(key.fragment.flat));
    s.push_str(&inputs_struct(key.inputs));
    s.push_str(&vertex_function(key));
    s.push_str(&fragment_function(&key.fragment));
    s
}

/// Applies the D3D-to-Metal screen mapping to a clip-space position:
/// the half-pixel shift of D3D's integer pixel centres and the depth bias.
const CLIP_FIXUP: &str = r#"    {
        float4 vp = u[22];
        out.position.x += out.position.w / vp.z;
        out.position.y -= out.position.w / vp.w;
        out.position.z -= u[23].x * out.position.w;
    }
"#;

fn fog_factor_expr(mode: u8, dist: &str, misc: &str) -> String {
    match u32::from(mode) {
        FOG_LINEAR => format!("saturate(({misc}.z - {dist}) / max({misc}.z - {misc}.y, 1e-6))"),
        FOG_EXP => format!("saturate(exp(-{misc}.w * {dist}))"),
        FOG_EXP2 => format!("saturate(exp(-({misc}.w * {dist}) * ({misc}.w * {dist})))"),
        _ => "1.0".to_string(),
    }
}

fn vertex_function(key: &ProgramKey) -> String {
    let mut s = String::from(
        "vertex V2F vs_main(VIn in [[stage_in]], constant float4* u [[buffer(16)]], constant float4* c [[buffer(17)]]) {\n    V2F out;\n",
    );
    let input = |r: u32, default: &str| -> String {
        if key.inputs & (1 << r) != 0 { format!("in.v{r}") } else { default.to_string() }
    };
    for i in 0..MAX_STAGES {
        let _ = writeln!(s, "    out.t{i} = float4(0.0, 0.0, 0.0, 1.0);");
    }
    match &key.vertex {
        VertexProgram::Shader { body, vertex_fog } => {
            for r in 0..16 {
                let _ = writeln!(s, "    float4 v{r} = {};", input(r, "float4(0.0, 0.0, 0.0, 1.0)"));
            }
            s.push_str(&body.text);
            s.push_str("    out.position = oPos;\n    out.d0 = saturate(oD0);\n    out.d1 = saturate(oD1);\n");
            for i in 0..MAX_STAGES {
                let _ = writeln!(s, "    out.t{i} = oT{i};");
            }
            s.push_str("    out.point_size = clamp(oPts.x > 0.0 ? oPts.x : u[23].y, u[23].z, u[23].w);\n");
            s.push_str("    out.depth = out.position.w;\n");
            if *vertex_fog != 0 {
                let _ = writeln!(s, "    out.fog = {};", fog_factor_expr(*vertex_fog, "oFog.x", "u[20]"));
            } else {
                s.push_str("    out.fog = saturate(oFog.x);\n");
            }
            s.push_str(CLIP_FIXUP);
        }
        VertexProgram::Fixed(f) => fixed_vertex(&mut s, f, &input),
    }
    s.push_str("    return out;\n}\n");
    s
}

fn fixed_vertex(s: &mut String, f: &FixedVertexKey, input: &dyn Fn(u32, &str) -> String) {
    let pos = input(REG_POSITION, "float4(0.0, 0.0, 0.0, 1.0)");
    let diffuse_in = if f.has_diffuse { input(REG_DIFFUSE, "float4(1.0)") } else { "float4(1.0)".into() };
    let specular_in = if f.has_specular { input(REG_SPECULAR, "float4(0.0)") } else { "float4(0.0)".into() };
    let _ = writeln!(s, "    float4 diffuse_in = {diffuse_in};\n    float4 specular_in = {specular_in};");
    if f.pretransformed {
        // Screen-space position: x, y in pixels, z in depth units, w = 1/w.
        let _ = writeln!(
            s,
            r#"    float4 p = {pos};
    float4 vp = u[22];
    float w = (p.w != 0.0) ? 1.0 / p.w : 1.0;
    float zr = u[25].x - u[24].w;
    float ndcz = (zr != 0.0) ? (p.z - u[24].w) / zr : p.z;
    float2 ndc = float2(((p.x + 0.5) - vp.x) / vp.z * 2.0 - 1.0, 1.0 - ((p.y + 0.5) - vp.y) / vp.w * 2.0);
    out.position = float4(ndc * w, (ndcz - u[23].x) * w, w);
    out.depth = w;
    float3 eye = float3(0.0);
    float3 normal = float3(0.0, 0.0, 1.0);
    out.d0 = diffuse_in;
    out.d1 = specular_in;
    out.fog = specular_in.a;"#
        );
    } else {
        let normal = if f.has_normal { input(REG_NORMAL, "float4(0.0)") } else { "float4(0.0)".into() };
        let _ = writeln!(
            s,
            r#"    float4 p = float4({pos}.xyz, 1.0);
    float3 eye = mul_rows(p, u + 0).xyz;
    float3 normal = mul_rows3({normal}.xyz, u + 12);"#
        );
        if f.normalize_normals {
            s.push_str("    normal = normalize(normal);\n");
        }
        s.push_str("    out.position = mul_rows(p, u + 8);\n    out.depth = out.position.w;\n");
        if f.lighting {
            fixed_lighting(s, f);
        } else {
            s.push_str("    out.d0 = diffuse_in;\n    out.d1 = specular_in;\n");
        }
        // Fog factor carried in the varying; specular alpha when no
        // per-vertex fog mode is selected.
        if f.vertex_fog != 0 {
            let dist = if f.range_fog { "length(eye)" } else { "abs(eye.z)" };
            let _ = writeln!(s, "    out.fog = {};", fog_factor_expr(f.vertex_fog, dist, "u[20]"));
        } else {
            s.push_str("    out.fog = out.d1.a;\n");
        }
        s.push_str(CLIP_FIXUP);
    }
    // Point size.
    let psize = if f.has_psize { input(REG_PSIZE, "float4(1.0)") + ".x" } else { "u[23].y".to_string() };
    if f.point_scale && !f.pretransformed {
        let _ = writeln!(
            s,
            "    {{ float d = length(eye); float3 k = u[24].xyz; out.point_size = clamp(u[22].w * {psize} * rsqrt(max(k.x + k.y * d + k.z * d * d, 1e-12)), u[23].z, u[23].w); }}"
        );
    } else {
        let _ = writeln!(s, "    out.point_size = clamp({psize}, u[23].z, u[23].w);");
    }
    // Texture coordinates.
    for (i, t) in f.tex.iter().enumerate() {
        let src = match u32::from(t.generate) << 16 {
            0 => {
                if t.input_dims == 0 {
                    "float4(0.0, 0.0, 0.0, 0.0)".to_string()
                } else {
                    let v = input(REG_TEXCOORD0 + u32::from(t.index), "float4(0.0)");
                    // Pad the set with 1 after its last component, as D3D
                    // does before a texture transform.
                    match t.input_dims {
                        1 => format!("float4({v}.x, 1.0, 0.0, 0.0)"),
                        2 => format!("float4({v}.xy, 1.0, 0.0)"),
                        3 => format!("float4({v}.xyz, 1.0)"),
                        _ => v,
                    }
                }
            }
            super::types::TCI_CAMERASPACENORMAL => "float4(normal, 1.0)".to_string(),
            super::types::TCI_CAMERASPACEPOSITION => "float4(eye, 1.0)".to_string(),
            super::types::TCI_CAMERASPACEREFLECTIONVECTOR => {
                "float4(reflect(normalize(eye), normalize(normal)), 1.0)".to_string()
            }
            _ => "float4(0.0)".to_string(),
        };
        if t.transform_count != 0 && !f.pretransformed {
            let _ = writeln!(s, "    out.t{i} = mul_rows({src}, u + {});", vsu::TEX_MATRIX + 4 * i);
        } else {
            let _ = writeln!(s, "    out.t{i} = {src};");
        }
    }
}

fn fixed_lighting(s: &mut String, f: &FixedVertexKey) {
    let src = |which: usize, material: &str| -> String {
        match u32::from(f.material_sources[which]) {
            MCS_COLOR1 => "diffuse_in".to_string(),
            MCS_COLOR2 => "specular_in".to_string(),
            _ => material.to_string(),
        }
    };
    let _ = writeln!(
        s,
        r#"    float4 md = {};
    float4 ms = {};
    float4 ma = {};
    float4 me = {};
    float3 amb = u[21].rgb;
    float3 dif = float3(0.0);
    float3 spe = float3(0.0);
    float3 to_eye = {};"#,
        src(0, "u[16]"),
        src(1, "u[18]"),
        src(2, "u[17]"),
        src(3, "u[19]"),
        if f.local_viewer { "-normalize(eye)" } else { "float3(0.0, 0.0, -1.0)" }
    );
    for (i, &kind) in f.lights.iter().enumerate() {
        let b = vsu::LIGHTS + i * vsu::LIGHT_STRIDE;
        let _ = writeln!(s, "    {{");
        match u32::from(kind) {
            super::types::LIGHT_DIRECTIONAL => {
                let _ = writeln!(s, "        float3 l = -normalize(u[{}].xyz);\n        float att = 1.0;", b + 4);
            }
            kind => {
                let _ = writeln!(
                    s,
                    r#"        float3 dv = u[{pos}].xyz - eye;
        float d = length(dv);
        float3 l = dv / max(d, 1e-12);
        float3 a = u[{att}].xyz;
        float att = (d <= u[{pos}].w) ? 1.0 / max(a.x + a.y * d + a.z * d * d, 1e-12) : 0.0;"#,
                    pos = b + 3,
                    att = b + 5
                );
                if kind == super::types::LIGHT_SPOT {
                    let _ = writeln!(
                        s,
                        r#"        float rho = dot(-l, normalize(u[{dir}].xyz));
        float2 cs = u[{spot}].xy;
        float spot = (rho > cs.x) ? 1.0 : ((rho <= cs.y) ? 0.0 : pow(saturate((rho - cs.y) / max(cs.x - cs.y, 1e-6)), u[{dir}].w));
        att *= spot;"#,
                        dir = b + 4,
                        spot = b + 6
                    );
                }
            }
        }
        let _ = writeln!(
            s,
            r#"        amb += att * u[{amb}].rgb;
        float ndl = dot(normal, l);
        if (ndl > 0.0) {{
            dif += att * ndl * u[{dif}].rgb;"#,
            amb = b + 2,
            dif = b
        );
        if f.specular {
            let _ = writeln!(
                s,
                r#"            float ndh = dot(normal, normalize(to_eye + l));
            if (ndh > 0.0 && u[20].x > 0.0) {{ spe += att * pow(ndh, u[20].x) * u[{sp}].rgb; }}"#,
                sp = b + 1
            );
        }
        s.push_str("        }\n    }\n");
    }
    s.push_str(
        "    out.d0 = float4(saturate(me.rgb + ma.rgb * amb + md.rgb * dif), saturate(md.a));\n    out.d1 = float4(saturate(ms.rgb * spe), saturate(ms.a));\n",
    );
}

fn arg_expr(arg: u8, alpha: bool) -> String {
    let arg = u32::from(arg);
    let base = match arg & ta::SELECTMASK {
        ta::DIFFUSE => "in.d0",
        ta::CURRENT => "cur",
        ta::TEXTURE => "tex",
        ta::TFACTOR => "f[0]",
        ta::SPECULAR => "in.d1",
        ta::TEMP => "tmp",
        _ => "float4(1.0)",
    };
    let mut e = base.to_string();
    if arg & ta::COMPLEMENT != 0 {
        e = format!("(1.0 - {e})");
    }
    if alpha || arg & ta::ALPHAREPLICATE != 0 {
        e = format!("{e}.aaaa");
    }
    e
}

/// The expression of texture op `op` on `float4` arguments.
fn op_expr(op: u32, a: [String; 3], stage_alpha_tex: &str) -> String {
    let [a0, a1, a2] = a;
    match op {
        top::SELECTARG1 => a1,
        top::SELECTARG2 => a2,
        top::MODULATE => format!("{a1} * {a2}"),
        top::MODULATE2X => format!("{a1} * {a2} * 2.0"),
        top::MODULATE4X => format!("{a1} * {a2} * 4.0"),
        top::ADD => format!("{a1} + {a2}"),
        top::ADDSIGNED => format!("{a1} + {a2} - 0.5"),
        top::ADDSIGNED2X => format!("({a1} + {a2} - 0.5) * 2.0"),
        top::SUBTRACT => format!("{a1} - {a2}"),
        top::ADDSMOOTH => format!("{a1} + {a2} - {a1} * {a2}"),
        top::BLENDDIFFUSEALPHA => format!("mix({a2}, {a1}, in.d0.a)"),
        top::BLENDTEXTUREALPHA => format!("mix({a2}, {a1}, {stage_alpha_tex})"),
        top::BLENDFACTORALPHA => format!("mix({a2}, {a1}, f[0].a)"),
        top::BLENDTEXTUREALPHAPM => format!("{a1} + {a2} * (1.0 - {stage_alpha_tex})"),
        top::BLENDCURRENTALPHA => format!("mix({a2}, {a1}, cur.a)"),
        top::PREMODULATE => a1,
        top::MODULATEALPHA_ADDCOLOR => format!("{a1} + {a1}.a * {a2}"),
        top::MODULATECOLOR_ADDALPHA => format!("{a1} * {a2} + {a1}.a"),
        top::MODULATEINVALPHA_ADDCOLOR => format!("(1.0 - {a1}.a) * {a2} + {a1}"),
        top::MODULATEINVCOLOR_ADDALPHA => format!("(1.0 - {a1}) * {a2} + {a1}.a"),
        top::DOTPRODUCT3 => format!("float4(saturate(4.0 * dot(({a1}).rgb - 0.5, ({a2}).rgb - 0.5)))"),
        top::MULTIPLYADD => format!("{a0} + {a1} * {a2}"),
        top::LERP => format!("mix({a2}, {a1}, {a0})"),
        _ => "cur".to_string(),
    }
}

fn compare_expr(func: u8, a: &str, b: &str) -> String {
    match u32::from(func) {
        CMP_NEVER => "false".into(),
        CMP_LESS => format!("{a} < {b}"),
        CMP_EQUAL => format!("{a} == {b}"),
        CMP_LESSEQUAL => format!("{a} <= {b}"),
        CMP_GREATER => format!("{a} > {b}"),
        CMP_NOTEQUAL => format!("{a} != {b}"),
        CMP_GREATEREQUAL => format!("{a} >= {b}"),
        _ => "true".into(),
    }
}

fn fragment_function(k: &FragmentKey) -> String {
    let mut s = String::from("fragment float4 fs_main(V2F in [[stage_in]], constant float4* f [[buffer(0)]]");
    if k.point_sprite {
        s.push_str(", float2 point_coord [[point_coord]]");
    }
    for (i, st) in k.stages.iter().enumerate() {
        match st.texture {
            TexKind::Tex2D => {
                let _ = write!(s, ", texture2d<float> tex{i} [[texture({i})]], sampler smp{i} [[sampler({i})]]");
            }
            TexKind::Cube => {
                let _ = write!(s, ", texturecube<float> tex{i} [[texture({i})]], sampler smp{i} [[sampler({i})]]");
            }
            TexKind::None => {}
        }
    }
    s.push_str(") {\n    float4 cur = in.d0;\n    float4 tmp = float4(0.0);\n    float2 bump = float2(0.0);\n    float lum = 1.0;\n");
    for (i, st) in k.stages.iter().enumerate() {
        let color_op = u32::from(st.color_op);
        if color_op == top::DISABLE {
            break;
        }
        let _ = writeln!(s, "    {{ // stage {i}");
        let coord = if k.point_sprite { "float4(point_coord, 0.0, 1.0)".to_string() } else { format!("in.t{i}") };
        let _ = writeln!(s, "        float4 tc = {coord};");
        match st.texture {
            TexKind::Tex2D => {
                let mut uv = "tc.xy".to_string();
                if st.projected {
                    let w = match st.projected_count {
                        3 => "tc.z",
                        4 => "tc.w",
                        _ => "tc.y",
                    };
                    uv = format!("(tc.xy / {w})");
                }
                let _ = writeln!(
                    s,
                    "        float4 tex = tex{i}.sample(smp{i}, {uv} + bump, bias(f[{}].z)) * lum;",
                    fsu::STAGE_MISC + i
                );
            }
            TexKind::Cube => {
                let _ = writeln!(
                    s,
                    "        float4 tex = tex{i}.sample(smp{i}, tc.xyz, bias(f[{}].z)) * lum;",
                    fsu::STAGE_MISC + i
                );
            }
            TexKind::None => s.push_str("        float4 tex = float4(0.0, 0.0, 0.0, 1.0);\n"),
        }
        s.push_str("        bump = float2(0.0);\n        lum = 1.0;\n");
        let result = if st.result_temp { "tmp" } else { "cur" };
        let tex_alpha = "tex.a";
        if color_op == top::BUMPENVMAP || color_op == top::BUMPENVMAPLUMINANCE {
            let m = fsu::BUMP_MATRIX + i;
            let _ = writeln!(s, "        bump = float2(dot(tex.xy, f[{m}].xz), dot(tex.xy, f[{m}].yw));");
            if color_op == top::BUMPENVMAPLUMINANCE {
                let _ = writeln!(s, "        lum = saturate(tex.z * f[{0}].x + f[{0}].y);", fsu::STAGE_MISC + i);
            }
            s.push_str("    }\n");
            continue;
        }
        let cargs = st.color_args.map(|a| arg_expr(a, false));
        let color = op_expr(color_op, cargs, tex_alpha);
        let alpha_op = u32::from(st.alpha_op);
        let alpha = if color_op == top::DOTPRODUCT3 {
            None
        } else if alpha_op == top::DISABLE || alpha_op == top::BUMPENVMAP || alpha_op == top::BUMPENVMAPLUMINANCE {
            Some("cur.a".to_string())
        } else {
            let aargs = st.alpha_args.map(|a| arg_expr(a, true));
            Some(format!("({}).a", op_expr(alpha_op, aargs, tex_alpha)))
        };
        let _ = writeln!(s, "        float4 c = saturate({color});");
        match alpha {
            Some(a) => {
                let _ = writeln!(s, "        {result} = float4(c.rgb, saturate({a}));");
            }
            None => {
                let _ = writeln!(s, "        {result} = c;");
            }
        }
        s.push_str("    }\n");
    }
    if k.specular_add {
        s.push_str("    cur.rgb = saturate(cur.rgb + in.d1.rgb);\n");
    }
    if k.fog_enable {
        if k.table_fog != FOG_NONE as u8 {
            let _ = writeln!(s, "    float fogf = {};", fog_factor_expr(k.table_fog, "in.depth", "f[2]"));
        } else {
            s.push_str("    float fogf = saturate(in.fog);\n");
        }
        s.push_str("    cur.rgb = mix(f[1].rgb, cur.rgb, fogf);\n");
    }
    if u32::from(k.alpha_func) != CMP_ALWAYS {
        let cond = compare_expr(k.alpha_func, "round(saturate(cur.a) * 255.0)", "f[2].x");
        let _ = writeln!(s, "    if (!({cond})) discard_fragment();");
    }
    s.push_str("    return cur;\n}\n");
    s
}

/// The program of the clear and present helpers.
pub const UTILITY_SOURCE: &str = r#"#include <metal_stdlib>
using namespace metal;

struct ClearOut { float4 position [[position]]; };

vertex ClearOut clear_vs(uint vid [[vertex_id]], constant float4* p [[buffer(0)]]) {
    float2 uv = float2((vid << 1) & 2, vid & 2);
    ClearOut o;
    o.position = float4(uv * 2.0 - 1.0, p[1].x, 1.0);
    return o;
}

fragment float4 clear_fs(ClearOut in [[stage_in]], constant float4* p [[buffer(0)]]) {
    return p[0];
}

struct PresentOut { float4 position [[position]]; float2 uv; };

vertex PresentOut present_vs(uint vid [[vertex_id]]) {
    float2 uv = float2((vid << 1) & 2, vid & 2);
    PresentOut o;
    o.position = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    o.uv = uv;
    return o;
}

fragment float4 present_fs(PresentOut in [[stage_in]], texture2d<float> src [[texture(0)]], sampler s [[sampler(0)]],
                           constant float4* ramp [[buffer(0)]]) {
    float4 c = saturate(src.sample(s, in.uv));
    uint3 i = uint3(round(c.rgb * 255.0));
    return float4(ramp[i.r].r, ramp[i.g].g, ramp[i.b].b, 1.0);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_sources_name_their_entry_points() {
        let mut key = ProgramKey {
            inputs: 1 | 1 << REG_DIFFUSE | 1 << REG_TEXCOORD0,
            vertex: VertexProgram::Fixed(FixedVertexKey::default()),
            fragment: FragmentKey { alpha_func: CMP_ALWAYS as u8, ..Default::default() },
        };
        key.fragment.stages.push(StageKey {
            color_op: top::MODULATE as u8,
            color_args: [0, ta::TEXTURE as u8, ta::DIFFUSE as u8],
            alpha_op: top::SELECTARG1 as u8,
            alpha_args: [0, ta::TEXTURE as u8, 0],
            texture: TexKind::Tex2D,
            ..Default::default()
        });
        let src = generate(&key);
        assert!(src.contains("vertex V2F vs_main"));
        assert!(src.contains("fragment float4 fs_main"));
        assert!(src.contains("tex0.sample"));
    }
}
