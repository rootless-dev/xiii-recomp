//! Direct3D 8 vertex shader declarations and vs.1.x bytecode.
//!
//! A declaration (`D3DVSD_*` tokens) binds stream data to input
//! registers; with no function it drives the fixed-function pipeline, with
//! a vs.1.0/1.1 function the bytecode is translated to an MSL function body
//! (see `shadergen::VertexProgram::Shader`).

use std::fmt::Write;

/// Data type of a declared vertex element (`D3DVSDT_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ElementType {
    Float1,
    Float2,
    Float3,
    Float4,
    Color,
    UByte4,
    Short2,
    Short4,
}

impl ElementType {
    pub fn from_d3d(t: u32) -> Option<Self> {
        Some(match t {
            0 => ElementType::Float1,
            1 => ElementType::Float2,
            2 => ElementType::Float3,
            3 => ElementType::Float4,
            4 => ElementType::Color,
            5 => ElementType::UByte4,
            6 => ElementType::Short2,
            7 => ElementType::Short4,
            _ => return None,
        })
    }

    pub fn size(self) -> u32 {
        match self {
            ElementType::Float1 | ElementType::Color | ElementType::UByte4 | ElementType::Short2 => 4,
            ElementType::Float2 | ElementType::Short4 => 8,
            ElementType::Float3 => 12,
            ElementType::Float4 => 16,
        }
    }

    pub fn components(self) -> u8 {
        match self {
            ElementType::Float1 => 1,
            ElementType::Float2 | ElementType::Short2 => 2,
            ElementType::Float3 => 3,
            _ => 4,
        }
    }
}

/// One input register loaded from a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Element {
    pub stream: u8,
    pub offset: u16,
    pub register: u8,
    pub kind: ElementType,
}

/// A parsed declaration.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Declaration {
    pub elements: Vec<Element>,
    /// Constants loaded when the shader is set: (first register, values).
    pub constants: Vec<(u32, Vec<[f32; 4]>)>,
    /// Token count including the end token.
    pub tokens: usize,
}

/// Parses `D3DVSD_*` tokens up to `D3DVSD_END`.
pub fn parse_declaration(tokens: &[u32]) -> Result<Declaration, String> {
    let mut decl = Declaration::default();
    let mut stream = 0u8;
    let mut offset = 0u32;
    let mut i = 0;
    while i < tokens.len() {
        let t = tokens[i];
        i += 1;
        match t >> 29 {
            0 => {}
            1 => {
                // STREAM (bit 28 set selects the tessellator stream).
                stream = (t & 0xf) as u8;
                offset = 0;
            }
            2 => {
                if t & 0x1000_0000 != 0 {
                    offset += 4 * ((t >> 16) & 0xf);
                } else {
                    let kind = ElementType::from_d3d((t >> 16) & 0xf).ok_or(format!("bad data type in {t:#x}"))?;
                    decl.elements.push(Element { stream, offset: offset as u16, register: (t & 0x1f) as u8, kind });
                    offset += kind.size();
                }
            }
            3 => {}
            4 => {
                let count = ((t >> 25) & 0xf) as usize;
                let addr = t & 0x7f;
                let mut values = Vec::with_capacity(count);
                for k in 0..count {
                    let base = i + 4 * k;
                    let v = tokens.get(base..base + 4).ok_or("truncated constant block")?;
                    values.push([f32::from_bits(v[0]), f32::from_bits(v[1]), f32::from_bits(v[2]), f32::from_bits(v[3])]);
                }
                i += 4 * count;
                decl.constants.push((addr, values));
            }
            5 => i += ((t >> 24) & 0x1f) as usize,
            7 => {
                decl.tokens = i;
                return Ok(decl);
            }
            _ => return Err(format!("unknown declaration token {t:#x}")),
        }
    }
    Err("declaration without D3DVSD_END".into())
}

const REG_TEMP: u32 = 0;
const REG_INPUT: u32 = 1;
const REG_CONST: u32 = 2;
const REG_ADDR: u32 = 3;
const REG_RASTOUT: u32 = 4;
const REG_ATTROUT: u32 = 5;
const REG_TEXCRDOUT: u32 = 6;

/// Number of constant registers of a vs.1.1 shader.
pub const CONSTANTS: usize = 96;

fn opcode_params(op: u32) -> Option<usize> {
    Some(match op {
        0 => 0,
        1 | 6 | 7 | 14 | 15 | 16 | 19 | 78 | 79 => 2,
        2 | 3 | 5 | 8 | 9 | 10 | 11 | 12 | 13 | 17 | 20 | 21 | 22 | 23 | 24 => 3,
        4 | 18 => 4,
        _ => return None,
    })
}

/// A translated vertex shader.
#[derive(Clone, Debug, PartialEq)]
pub struct Translated {
    pub body: String,
    /// Input registers the shader reads.
    pub inputs: u32,
}

fn swizzle(bits: u32) -> String {
    let c = ['x', 'y', 'z', 'w'];
    (0..4).map(|i| c[((bits >> (2 * i)) & 3) as usize]).collect()
}

fn mask(bits: u32) -> String {
    let c = ['x', 'y', 'z', 'w'];
    (0..4).filter(|i| bits & (1 << i) != 0).map(|i| c[i]).collect()
}

struct Translator {
    out: String,
    inputs: u32,
}

impl Translator {
    fn reg_name(&mut self, t: u32, relative: bool, defs: &[(u32, [f32; 4])]) -> Result<String, String> {
        let kind = (t >> 28) & 7;
        let n = t & 0x7ff;
        Ok(match kind {
            REG_TEMP => format!("r[{n}]"),
            REG_INPUT => {
                self.inputs |= 1 << n;
                format!("v{n}")
            }
            REG_CONST => {
                if let Some((_, v)) = defs.iter().find(|(r, _)| *r == n).filter(|_| !relative) {
                    format!("float4({:?}, {:?}, {:?}, {:?})", v[0], v[1], v[2], v[3])
                } else if relative {
                    format!("c[clamp(a0 + {n}, 0, {})]", CONSTANTS - 1)
                } else {
                    format!("c[{n}]")
                }
            }
            REG_ADDR => "float4(float(a0))".to_string(),
            REG_RASTOUT => match n {
                0 => "oPos".into(),
                1 => "oFog".into(),
                _ => "oPts".into(),
            },
            REG_ATTROUT => format!("oD{}", n.min(1)),
            REG_TEXCRDOUT => format!("oT{}", n.min(7)),
            _ => return Err(format!("register type {kind}")),
        })
    }

    fn src(&mut self, t: u32, defs: &[(u32, [f32; 4])]) -> Result<String, String> {
        let name = self.reg_name(t, t & (1 << 13) != 0, defs)?;
        let sw = swizzle((t >> 16) & 0xff);
        let v = if sw == "xyzw" { name } else { format!("{name}.{sw}") };
        Ok(match (t >> 24) & 0xf {
            0 => v,
            1 => format!("(-{v})"),
            _ => return Err(format!("source modifier {:#x} in a vertex shader", (t >> 24) & 0xf)),
        })
    }
}

/// Translates vs.1.0/vs.1.1 bytecode into an MSL function body that reads
/// `v0..v15` and constants `c[]`, and writes `oPos`, `oD0`, `oD1`,
/// `oT0..oT7`, `oFog` and `oPts`.
pub fn translate(code: &[u32]) -> Result<Translated, String> {
    let version = *code.first().ok_or("empty shader")?;
    if version & 0xffff_0000 != 0xfffe_0000 || (version & 0xffff) > 0x0101 {
        return Err(format!("unsupported vertex shader version {version:#x}"));
    }
    let mut tr = Translator { out: String::new(), inputs: 0 };
    let mut defs: Vec<(u32, [f32; 4])> = Vec::new();
    // Constants defined in the shader body apply to the whole program.
    let mut i = 1;
    while i < code.len() {
        let op = code[i] & 0xffff;
        if code[i] == 0x0000_ffff {
            break;
        }
        if op == 0xfffe {
            i += 1 + ((code[i] >> 16) & 0x7fff) as usize;
            continue;
        }
        if op == 81 {
            let v = code.get(i + 2..i + 6).ok_or("truncated def")?;
            defs.push((code[i + 1] & 0x7ff, [v[0], v[1], v[2], v[3]].map(f32::from_bits)));
            i += 6;
            continue;
        }
        i += 1 + opcode_params(op).ok_or(format!("unknown vertex shader opcode {op}"))?;
    }
    tr.out.push_str(
        "    float4 r[12];\n    for (int i = 0; i < 12; i++) r[i] = float4(0.0);\n    int a0 = 0;\n    float4 oPos = float4(0.0, 0.0, 0.0, 1.0);\n    float4 oD0 = float4(1.0);\n    float4 oD1 = float4(0.0);\n    float4 oFog = float4(1.0);\n    float4 oPts = float4(0.0);\n",
    );
    for t in 0..8 {
        let _ = writeln!(tr.out, "    float4 oT{t} = float4(0.0, 0.0, 0.0, 1.0);");
    }
    let mut i = 1;
    while i < code.len() {
        let token = code[i];
        if token == 0x0000_ffff {
            break;
        }
        let op = token & 0xffff;
        if op == 0xfffe {
            i += 1 + ((token >> 16) & 0x7fff) as usize;
            continue;
        }
        if op == 81 {
            i += 6;
            continue;
        }
        let n = opcode_params(op).unwrap();
        let params = code.get(i + 1..i + 1 + n).ok_or("truncated instruction")?;
        i += 1 + n;
        if n == 0 {
            continue;
        }
        let d = params[0];
        let dest_kind = (d >> 28) & 7;
        let dmask = mask((d >> 16) & 0xf);
        let s: Vec<String> = params[1..].iter().map(|&p| tr.src(p, &defs)).collect::<Result<_, _>>()?;
        let w = |e: &str| format!("({e}).w");
        let expr = match op {
            1 => s[0].clone(),
            2 => format!("{} + {}", s[0], s[1]),
            3 => format!("{} - {}", s[0], s[1]),
            4 => format!("{} * {} + {}", s[0], s[1], s[2]),
            5 => format!("{} * {}", s[0], s[1]),
            6 => format!("float4({0} == 0.0 ? INFINITY : 1.0 / {0})", w(&s[0])),
            7 => format!("float4({0} == 0.0 ? INFINITY : rsqrt(abs({0})))", w(&s[0])),
            8 => format!("float4(dot(({}).xyz, ({}).xyz))", s[0], s[1]),
            9 => format!("float4(dot({}, {}))", s[0], s[1]),
            10 => format!("min({}, {})", s[0], s[1]),
            11 => format!("max({}, {})", s[0], s[1]),
            12 => format!("select(float4(0.0), float4(1.0), {} < {})", s[0], s[1]),
            13 => format!("select(float4(0.0), float4(1.0), {} >= {})", s[0], s[1]),
            14 => format!("float4(exp2({}))", w(&s[0])),
            15 => format!("float4({0} == 0.0 ? -INFINITY : log2(abs({0})))", w(&s[0])),
            16 => format!(
                "lit_d3d({})",
                s[0]
            ),
            17 => format!("float4(1.0, ({0}).y * ({1}).y, ({0}).z, ({1}).w)", s[0], s[1]),
            18 => format!("mix({}, {}, {})", s[2], s[1], s[0]),
            19 => format!("fract({})", s[0]),
            20 | 21 | 22 | 23 | 24 => {
                let rows = match op {
                    20 | 22 => 4,
                    21 | 23 => 3,
                    _ => 2,
                };
                let dot = if op == 20 || op == 21 { "dot" } else { "dot3" };
                let cbase = params[2];
                let mut parts = Vec::new();
                for k in 0..rows {
                    let row = tr.src((cbase & !0x7ff) | ((cbase & 0x7ff) + k), &defs)?;
                    if dot == "dot" {
                        parts.push(format!("dot({}, {row})", s[0]));
                    } else {
                        parts.push(format!("dot(({}).xyz, ({row}).xyz)", s[0]));
                    }
                }
                while parts.len() < 4 {
                    parts.push("0.0".into());
                }
                format!("float4({})", parts.join(", "))
            }
            78 => format!(
                "float4(exp2(floor({0})), fract({0}), exp2({0}), 1.0)",
                w(&s[0])
            ),
            79 => format!(
                "log_d3d({})",
                w(&s[0])
            ),
            _ => return Err(format!("opcode {op}")),
        };
        if dest_kind == REG_ADDR {
            let _ = writeln!(tr.out, "    a0 = int(floor(({expr}).x));");
            continue;
        }
        let dest = tr.reg_name(d, false, &[])?;
        if dmask == "xyzw" {
            let _ = writeln!(tr.out, "    {dest} = {expr};");
        } else {
            let _ = writeln!(tr.out, "    {dest}.{dmask} = ({expr}).{dmask};");
        }
    }
    Ok(Translated { body: tr.out, inputs: tr.inputs })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarations_map_streams_to_registers() {
        let tokens = [
            0x2000_0000,                  // STREAM(0)
            0x4000_0000 | 2 << 16,        // REG(v0, FLOAT3)
            0x4000_0000 | 4 << 16 | 5,    // REG(v5, D3DCOLOR)
            0x5000_0000 | 2 << 16,        // SKIP(2)
            0x4000_0000 | 1 << 16 | 7,    // REG(v7, FLOAT2)
            0x2000_0001,                  // STREAM(1)
            0x4000_0000 | 2 << 16 | 3,    // REG(v3, FLOAT3)
            0x8000_0000 | 1 << 25 | 4,    // CONST(c4, 1)
            1.0f32.to_bits(),
            2.0f32.to_bits(),
            3.0f32.to_bits(),
            4.0f32.to_bits(),
            0xffff_ffff,
        ];
        let d = parse_declaration(&tokens).unwrap();
        assert_eq!(d.tokens, tokens.len());
        assert_eq!(
            d.elements,
            vec![
                Element { stream: 0, offset: 0, register: 0, kind: ElementType::Float3 },
                Element { stream: 0, offset: 12, register: 5, kind: ElementType::Color },
                Element { stream: 0, offset: 24, register: 7, kind: ElementType::Float2 },
                Element { stream: 1, offset: 0, register: 3, kind: ElementType::Float3 },
            ]
        );
        assert_eq!(d.constants, vec![(4, vec![[1.0, 2.0, 3.0, 4.0]])]);
    }

    #[test]
    fn translates_arithmetic_and_matrix_ops() {
        // vs.1.1; m4x4 oPos, v0, c0; mov oD0, c4; dp3 r1.w, v1, v1; rsq r0.x, r1.w
        let code = [
            0xfffe_0101,
            20,
            0x80_0f_0000 | REG_RASTOUT << 28,
            0x80_e4_0000 | REG_INPUT << 28,
            0x80_e4_0000 | REG_CONST << 28,
            1,
            0x80_0f_0000 | REG_ATTROUT << 28,
            0x80_e4_0004 | REG_CONST << 28,
            8,
            0x80_08_0001 | REG_TEMP << 28,
            0x80_e4_0001 | REG_INPUT << 28,
            0x80_e4_0001 | REG_INPUT << 28,
            7,
            0x80_01_0000 | REG_TEMP << 28,
            0x80_ff_0001 | REG_TEMP << 28,
            0x0000_ffff,
        ];
        let t = translate(&code).unwrap();
        assert_eq!(t.inputs, 0b11);
        assert!(t.body.contains("oPos = float4(dot(v0, c[0]), dot(v0, c[1]), dot(v0, c[2]), dot(v0, c[3]));"), "{}", t.body);
        assert!(t.body.contains("oD0 = c[4];"));
        assert!(t.body.contains("r[1].w = (float4(dot((v1).xyz, (v1).xyz))).w;"));
        assert!(t.body.contains("r[0].x = (float4((r[1].wwww).w == 0.0 ? INFINITY : rsqrt(abs((r[1].wwww).w)))).x;"));
    }
}
