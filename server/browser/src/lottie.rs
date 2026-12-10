//! Draws the Lottie files Chromium ships its cursors as.
//!
//! It reads only what those files use: shape layers of groups holding Bézier paths and ellipses, solid fills and
//! strokes, merged paths that need no boolean operation, a rotation animated by keyframes, and After Effects' drop
//! shadow, drawn the way Skottie, Chromium's Lottie player, draws it. Anything else is an error, so a file that needs
//! more fails its test instead of drawing wrong.

use anyhow::{Context as _, bail, ensure};
use serde_json::Value;
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, PixmapPaint, PremultipliedColorU8, Rect,
    Stroke, Transform,
};

/// Skottie's conversion from After Effects' blur size to a Gaussian sigma.
const BLUR_SIZE_TO_SIGMA: f32 = 0.3;

/// A parsed Lottie animation.
pub struct Animation {
    width: f32,
    height: f32,
    in_frame: f32,
    out_frame: f32,
    /// Topmost first, as Lottie lists them.
    layers: Vec<Layer>,
}

struct Layer {
    transform: LayerTransform,
    /// Applied in order, each to what the previous one produced.
    shadows: Vec<DropShadow>,
    /// Topmost first.
    paints: Vec<Painted>,
}

struct LayerTransform {
    anchor: (f32, f32),
    position: (f32, f32),
    scale: (f32, f32),
    rotation: Keyframes,
    opacity: f32,
}

/// A value that may change over the animation, as `(frame, value)` pairs in frame order.
struct Keyframes(Vec<(f32, f32)>);

struct Painted {
    path: Path,
    /// From the path's group to the layer.
    transform: Transform,
    color: Color,
    kind: PaintKind,
}

enum PaintKind {
    Fill(FillRule),
    Stroke(Stroke),
}

struct DropShadow {
    color: [f32; 4],
    /// 0 to 1.
    opacity: f32,
    /// Degrees clockwise from up.
    direction: f32,
    distance: f32,
    softness: f32,
    shadow_only: bool,
}

impl Animation {
    pub fn parse(json: &str) -> anyhow::Result<Self> {
        let root: Value = serde_json::from_str(json).context("invalid Lottie JSON")?;
        let layers = array(&root["layers"])?
            .iter()
            .map(Layer::parse)
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Self {
            width: number(&root["w"])?,
            height: number(&root["h"])?,
            in_frame: number(&root["ip"])?,
            out_frame: number(&root["op"])?,
            layers,
        })
    }

    /// The animation's size, in its own units.
    pub fn size(&self) -> (f32, f32) {
        (self.width, self.height)
    }

    /// Draws the animation `progress` of the way through, from 0 to 1, scaled by `scale` onto a `width`x`height`
    /// pixmap.
    pub fn render(&self, width: u32, height: u32, scale: f32, progress: f32) -> anyhow::Result<Pixmap> {
        let mut canvas = Pixmap::new(width, height).context("invalid cursor size")?;
        let frame = self.in_frame + progress.clamp(0.0, 1.0) * (self.out_frame - self.in_frame);
        for layer in self.layers.iter().rev() {
            let to_canvas = Transform::from_scale(scale, scale).pre_concat(layer.transform.at(frame));
            let mut drawn = Pixmap::new(width, height).context("invalid cursor size")?;
            for painted in layer.paints.iter().rev() {
                painted.draw(&mut drawn, to_canvas.pre_concat(painted.transform));
            }
            for shadow in &layer.shadows {
                drawn = shadow.apply(&drawn, scale);
            }
            let paint = PixmapPaint {
                opacity: layer.transform.opacity,
                ..PixmapPaint::default()
            };
            canvas.draw_pixmap(0, 0, drawn.as_ref(), &paint, Transform::identity(), None);
        }
        Ok(canvas)
    }
}

impl Layer {
    fn parse(layer: &Value) -> anyhow::Result<Self> {
        ensure!(layer["ty"] == 4, "only shape layers are supported");
        ensure!(layer.get("masksProperties").is_none(), "layer masks are not supported");
        let transform = &layer["ks"];
        let mut shadows = Vec::new();
        if let Some(effects) = layer.get("ef") {
            for effect in array(effects)? {
                if effect["en"] == 0 {
                    continue;
                }
                shadows.push(DropShadow::parse(effect)?);
            }
        }
        let mut paints = Vec::new();
        shapes(array(&layer["shapes"])?, Transform::identity(), 1.0, &mut paints)?;
        Ok(Self {
            transform: LayerTransform {
                anchor: pair(fixed(&transform["a"])?)?,
                position: pair(fixed(&transform["p"])?)?,
                scale: percent_pair(fixed(&transform["s"])?)?,
                rotation: Keyframes::parse(&transform["r"])?,
                opacity: number(fixed(&transform["o"])?)? / 100.0,
            },
            shadows,
            paints,
        })
    }
}

impl LayerTransform {
    fn at(&self, frame: f32) -> Transform {
        Transform::from_translate(self.position.0, self.position.1)
            .pre_rotate(self.rotation.at(frame))
            .pre_scale(self.scale.0, self.scale.1)
            .pre_translate(-self.anchor.0, -self.anchor.1)
    }
}

impl Keyframes {
    fn parse(property: &Value) -> anyhow::Result<Self> {
        if property["a"] != 1 {
            return Ok(Self(vec![(0.0, number(fixed(property)?)?)]));
        }
        let mut keys = Vec::new();
        for key in array(&property["k"])? {
            // Each key holds its start value; easing is ignored, as Chromium's keys use After Effects' near-linear
            // default.
            if let Some(start) = key.get("s") {
                keys.push((number(&key["t"])?, first_number(start)?));
            }
        }
        ensure!(!keys.is_empty(), "animated property without keyframes");
        Ok(Self(keys))
    }

    fn at(&self, frame: f32) -> f32 {
        let keys = &self.0;
        let next = keys.partition_point(|&(time, _)| time <= frame);
        match (next.checked_sub(1).map(|i| keys[i]), keys.get(next)) {
            (Some((t0, v0)), Some(&(t1, v1))) => v0 + (v1 - v0) * (frame - t0) / (t1 - t0),
            (Some((_, value)), None) | (None, Some(&(_, value))) => value,
            (None, None) => 0.0,
        }
    }
}

/// Collects the paints of a group's `items`, topmost first, and returns their geometry in the group's own space, which
/// the paints that follow the group in its parent also cover.
fn shapes(items: &[Value], to_layer: Transform, opacity: f32, paints: &mut Vec<Painted>) -> anyhow::Result<Vec<Path>> {
    let mut geometry: Vec<Path> = Vec::new();
    for item in items {
        match item["ty"].as_str() {
            Some("sh") => geometry.push(bezier(fixed(&item["ks"])?)?),
            Some("el") => {
                let (x, y) = pair(fixed(&item["p"])?)?;
                let (w, h) = pair(fixed(&item["s"])?)?;
                let rect = Rect::from_xywh(x - w / 2.0, y - h / 2.0, w, h).context("invalid ellipse")?;
                geometry.push(PathBuilder::from_oval(rect).context("invalid ellipse")?);
            }
            Some("gr") => {
                let group = array(&item["it"])?;
                let local = group
                    .iter()
                    .find(|item| item["ty"] == "tr")
                    .map(group_transform)
                    .transpose()?
                    .unwrap_or((Transform::identity(), 1.0));
                let inner = shapes(group, to_layer.pre_concat(local.0), opacity * local.1, paints)?;
                for path in inner {
                    geometry.push(path.transform(local.0).context("invalid group transform")?);
                }
            }
            Some("mm") => {
                // Mode 1 draws the paths together as they are; the boolean modes change nothing with one path.
                ensure!(
                    item["mm"] == 1 || geometry.len() <= 1,
                    "merging paths with mode {} is not supported",
                    item["mm"]
                );
            }
            Some("fl") => {
                let rule = if item["r"] == 2 {
                    FillRule::EvenOdd
                } else {
                    FillRule::Winding
                };
                if let Some(painted) = painted(&geometry, item, to_layer, opacity, PaintKind::Fill(rule))? {
                    paints.push(painted);
                }
            }
            Some("st") => {
                ensure!(item.get("d").is_none(), "dashed strokes are not supported");
                let width = number(fixed(&item["w"])?)?;
                if width <= 0.0 {
                    continue;
                }
                let stroke = Stroke {
                    width,
                    miter_limit: item.get("ml").map(number).transpose()?.unwrap_or(4.0),
                    line_cap: match item["lc"].as_u64() {
                        Some(2) => LineCap::Round,
                        Some(3) => LineCap::Square,
                        _ => LineCap::Butt,
                    },
                    line_join: match item["lj"].as_u64() {
                        Some(2) => LineJoin::Round,
                        Some(3) => LineJoin::Bevel,
                        _ => LineJoin::Miter,
                    },
                    dash: None,
                };
                if let Some(painted) = painted(&geometry, item, to_layer, opacity, PaintKind::Stroke(stroke))? {
                    paints.push(painted);
                }
            }
            Some("tr") => {}
            other => bail!("shape item {other:?} is not supported"),
        }
    }
    Ok(geometry)
}

fn painted(
    geometry: &[Path],
    item: &Value,
    transform: Transform,
    opacity: f32,
    kind: PaintKind,
) -> anyhow::Result<Option<Painted>> {
    let mut builder = PathBuilder::new();
    for path in geometry {
        builder.push_path(path);
    }
    let Some(path) = builder.finish() else {
        return Ok(None);
    };
    let rgba = array(fixed(&item["c"])?)?;
    let channel = |i: usize| rgba.get(i).map(number).transpose().map(|v| v.unwrap_or(1.0));
    let alpha = channel(3)? * opacity * number(fixed(&item["o"])?)? / 100.0;
    let color = Color::from_rgba(channel(0)?, channel(1)?, channel(2)?, alpha.clamp(0.0, 1.0))
        .context("invalid paint color")?;
    Ok(Some(Painted {
        path,
        transform,
        color,
        kind,
    }))
}

impl Painted {
    fn draw(&self, pixmap: &mut Pixmap, transform: Transform) {
        let mut paint = Paint::default();
        paint.set_color(self.color);
        paint.anti_alias = true;
        match &self.kind {
            PaintKind::Fill(rule) => pixmap.fill_path(&self.path, &paint, *rule, transform, None),
            PaintKind::Stroke(stroke) => pixmap.stroke_path(&self.path, &paint, stroke, transform, None),
        }
    }
}

fn group_transform(transform: &Value) -> anyhow::Result<(Transform, f32)> {
    let skew = transform.get("sk").map(fixed).transpose()?.map(number).transpose()?;
    ensure!(skew.unwrap_or(0.0) == 0.0, "skewed groups are not supported");
    let (px, py) = pair(fixed(&transform["p"])?)?;
    let (ax, ay) = pair(fixed(&transform["a"])?)?;
    let (sx, sy) = percent_pair(fixed(&transform["s"])?)?;
    let rotation = number(fixed(&transform["r"])?)?;
    let opacity = number(fixed(&transform["o"])?)? / 100.0;
    let local = Transform::from_translate(px, py)
        .pre_rotate(rotation)
        .pre_scale(sx, sy)
        .pre_translate(-ax, -ay);
    Ok((local, opacity))
}

fn bezier(shape: &Value) -> anyhow::Result<Path> {
    let points = |key: &str| -> anyhow::Result<Vec<(f32, f32)>> { array(&shape[key])?.iter().map(pair).collect() };
    let (vertices, ins, outs) = (points("v")?, points("i")?, points("o")?);
    ensure!(
        !vertices.is_empty() && vertices.len() == ins.len() && vertices.len() == outs.len(),
        "invalid Bézier path"
    );
    let closed = shape["c"].as_bool().unwrap_or(false);
    let mut builder = PathBuilder::new();
    builder.move_to(vertices[0].0, vertices[0].1);
    let segments = if closed { vertices.len() } else { vertices.len() - 1 };
    for from in 0..segments {
        let to = (from + 1) % vertices.len();
        let (a, b) = (vertices[from], vertices[to]);
        builder.cubic_to(
            a.0 + outs[from].0,
            a.1 + outs[from].1,
            b.0 + ins[to].0,
            b.1 + ins[to].1,
            b.0,
            b.1,
        );
    }
    if closed {
        builder.close();
    }
    builder.finish().context("empty Bézier path")
}

impl DropShadow {
    fn parse(effect: &Value) -> anyhow::Result<Self> {
        ensure!(
            effect["mn"] == "ADBE Drop Shadow",
            "effect {} is not supported",
            effect["mn"]
        );
        let mut shadow = Self {
            color: [0.0, 0.0, 0.0, 1.0],
            opacity: 0.5,
            direction: 135.0,
            distance: 5.0,
            softness: 0.0,
            shadow_only: false,
        };
        for parameter in array(&effect["ef"])? {
            let value = fixed(&parameter["v"])?;
            match parameter["mn"].as_str().unwrap_or_default() {
                "ADBE Drop Shadow-0001" => {
                    let rgba = array(value)?;
                    for (channel, value) in shadow.color.iter_mut().zip(rgba) {
                        *channel = number(value)?;
                    }
                }
                "ADBE Drop Shadow-0002" => shadow.opacity = number(value)? / 255.0,
                "ADBE Drop Shadow-0003" => shadow.direction = number(value)?,
                "ADBE Drop Shadow-0004" => shadow.distance = number(value)?,
                "ADBE Drop Shadow-0005" => shadow.softness = number(value)?,
                "ADBE Drop Shadow-0006" => shadow.shadow_only = number(value)? != 0.0,
                other => bail!("drop shadow parameter {other} is not supported"),
            }
        }
        Ok(shadow)
    }

    /// Draws `source` over its shadow, as Skottie does: the shadow is the source's coverage offset by `distance` in
    /// `direction`, blurred and tinted.
    fn apply(&self, source: &Pixmap, scale: f32) -> Pixmap {
        let (width, height) = (source.width() as usize, source.height() as usize);
        let angle = (90.0 - self.direction).to_radians();
        let (dx, dy) = (
            self.distance * angle.cos() * scale,
            -self.distance * angle.sin() * scale,
        );
        let coverage: Vec<f32> = source.pixels().iter().map(|p| f32::from(p.alpha()) / 255.0).collect();
        let sample = |x: isize, y: isize| -> f32 {
            match (usize::try_from(x), usize::try_from(y)) {
                (Ok(x), Ok(y)) if x < width && y < height => coverage[y * width + x],
                _ => 0.0,
            }
        };
        let (fx, fy) = (dx.floor(), dy.floor());
        let (tx, ty) = (dx - fx, dy - fy);
        let mut shifted = vec![0.0f32; width * height];
        for y in 0..height {
            for x in 0..width {
                // Bilinear sampling at (x - dx, y - dy).
                let sx = x as isize - fx as isize;
                let sy = y as isize - fy as isize;
                let top = sample(sx, sy) * (1.0 - tx) + sample(sx - 1, sy) * tx;
                let bottom = sample(sx, sy - 1) * (1.0 - tx) + sample(sx - 1, sy - 1) * tx;
                shifted[y * width + x] = top * (1.0 - ty) + bottom * ty;
            }
        }
        let blurred = gaussian_blur(&shifted, width, height, self.softness * BLUR_SIZE_TO_SIGMA * scale);
        let mut output = source.clone();
        output.fill(Color::TRANSPARENT);
        let [r, g, b, a] = self.color;
        for (pixel, coverage) in output.pixels_mut().iter_mut().zip(blurred) {
            let alpha = (coverage * a * self.opacity).clamp(0.0, 1.0);
            let channel = |c: f32| (c * alpha * 255.0).round() as u8;
            if let Some(color) =
                PremultipliedColorU8::from_rgba(channel(r), channel(g), channel(b), (alpha * 255.0).round() as u8)
            {
                *pixel = color;
            }
        }
        if !self.shadow_only {
            output.draw_pixmap(
                0,
                0,
                source.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
        }
        output
    }
}

fn gaussian_blur(values: &[f32], width: usize, height: usize, sigma: f32) -> Vec<f32> {
    if sigma < 0.01 {
        return values.to_vec();
    }
    let radius = (sigma * 3.0).ceil() as isize;
    let kernel: Vec<f32> = (-radius..=radius)
        .map(|i| (-(i * i) as f32 / (2.0 * sigma * sigma)).exp())
        .collect();
    let total: f32 = kernel.iter().sum();
    let kernel: Vec<f32> = kernel.into_iter().map(|k| k / total).collect();
    let pass = |input: &[f32], horizontal: bool| -> Vec<f32> {
        let mut output = vec![0.0; input.len()];
        for y in 0..height {
            for x in 0..width {
                let mut sum = 0.0;
                for (k, weight) in kernel.iter().enumerate() {
                    let offset = k as isize - radius;
                    let (sx, sy) = if horizontal {
                        (x as isize + offset, y as isize)
                    } else {
                        (x as isize, y as isize + offset)
                    };
                    if let (Ok(sx), Ok(sy)) = (usize::try_from(sx), usize::try_from(sy))
                        && sx < width
                        && sy < height
                    {
                        sum += input[sy * width + sx] * weight;
                    }
                }
                output[y * width + x] = sum;
            }
        }
        output
    };
    pass(&pass(values, true), false)
}

/// A property's value, which must not be animated.
fn fixed(property: &Value) -> anyhow::Result<&Value> {
    ensure!(property["a"] != 1, "only the layer rotation may be animated");
    property.get("k").context("property without a value")
}

fn array(value: &Value) -> anyhow::Result<&Vec<Value>> {
    value.as_array().context("expected an array")
}

fn number(value: &Value) -> anyhow::Result<f32> {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Lottie values are small; f32 is precise enough"
    )]
    value.as_f64().map(|v| v as f32).context("expected a number")
}

fn first_number(value: &Value) -> anyhow::Result<f32> {
    match value {
        Value::Array(values) => number(values.first().context("empty value")?),
        value => number(value),
    }
}

fn pair(value: &Value) -> anyhow::Result<(f32, f32)> {
    let values = array(value)?;
    ensure!(values.len() >= 2, "expected a point");
    Ok((number(&values[0])?, number(&values[1])?))
}

fn percent_pair(value: &Value) -> anyhow::Result<(f32, f32)> {
    let (x, y) = pair(value)?;
    Ok((x / 100.0, y / 100.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SQUARE: &str = r#"{"w":4,"h":4,"ip":0,"op":1,"layers":[{"ty":4,"ks":{"a":{"a":0,"k":[0,0]},"p":{"a":0,"k":[0,0]},
        "s":{"a":0,"k":[100,100]},"r":{"a":0,"k":0},"o":{"a":0,"k":100}},"shapes":[{"ty":"gr","it":[
        {"ty":"sh","ks":{"a":0,"k":{"c":true,"v":[[1,1],[3,1],[3,3],[1,3]],"i":[[0,0],[0,0],[0,0],[0,0]],
        "o":[[0,0],[0,0],[0,0],[0,0]]}}},
        ITEM
        {"ty":"fl","c":{"a":0,"k":[1,0,0,1]},"o":{"a":0,"k":100},"r":1},
        {"ty":"tr","p":{"a":0,"k":[0,0]},"a":{"a":0,"k":[0,0]},"s":{"a":0,"k":[100,100]},"r":{"a":0,"k":0},
        "o":{"a":0,"k":100}}]}]}]}"#;

    // oracle: mutant ignoring the transform or the fill color of a Lottie group.
    #[test]
    fn draws_a_filled_path_in_place() {
        let animation = Animation::parse(&SQUARE.replace("ITEM", "")).expect("parses");
        let pixmap = animation.render(8, 8, 2.0, 0.0).expect("renders");
        let at = |x: u32, y: u32| pixmap.pixel(x, y).expect("inside");
        assert_eq!((at(4, 4).red(), at(4, 4).alpha()), (255, 255));
        assert_eq!(at(0, 0).alpha(), 0);
        assert_eq!(at(7, 7).alpha(), 0);
    }

    // oracle: mutant drawing what it cannot read, such as a rounded corner or a boolean merge of several paths.
    #[test]
    fn rejects_what_it_does_not_draw() {
        for item in [
            r#"{"ty":"rd","r":{"a":0,"k":1}},"#,
            r#"{"ty":"sh","ks":{"a":0,"k":{"c":true,"v":[[0,0]],"i":[[0,0]],"o":[[0,0]]}}},{"ty":"mm","mm":3},"#,
        ] {
            assert!(Animation::parse(&SQUARE.replace("ITEM", item)).is_err(), "{item}");
        }
    }
}
