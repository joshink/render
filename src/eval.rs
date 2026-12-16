//! Dynamic value evaluation: literals, keyframes with easing, and `evalexpr`
//! math expressions.
//!
//! All timing and canvas context is passed explicitly via [`EvalContext`] so
//! evaluation is pure with respect to timeline state (no thread-local current
//! time).

use evalexpr::{ContextWithMutableFunctions, ContextWithMutableVariables, HashMapContext};
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock, PoisonError};

/// Timing and canvas dimensions needed to evaluate any dynamic property.
#[derive(Clone, Copy, Debug)]
pub struct EvalContext {
    /// Absolute timeline position in seconds (exposed as `time`).
    pub time: f32,
    /// Clip-relative position in seconds (exposed as `clip_time` / `clip.time`).
    pub clip_time: f32,
    /// Duration of the enclosing clip/transition in seconds (`clip.duration`).
    pub duration: f32,
    /// Composition width in pixels (`comp.width`).
    pub width: u32,
    /// Composition height in pixels (`comp.height`).
    pub height: u32,
}

impl EvalContext {
    pub const fn new(time: f32, clip_time: f32, duration: f32, width: u32, height: u32) -> Self {
        Self {
            time,
            clip_time,
            duration,
            width,
            height,
        }
    }

    /// Convenience constructor when absolute time equals clip-relative time
    /// (e.g., standalone expression evaluation or unit tests).
    pub const fn clip_only(clip_time: f32, duration: f32, width: u32, height: u32) -> Self {
        Self {
            time: clip_time,
            clip_time,
            duration,
            width,
            height,
        }
    }
}

/// An easing specification: either a named curve (`linear`, `ease_in`,
/// `ease_out`, `ease_in_out`) or CSS cubic-bezier control points
/// `[x1, y1, x2, y2]`.
#[derive(Deserialize, Debug, Clone, PartialEq)]
#[serde(untagged)]
pub enum Easing {
    Named(String),
    CubicBezier([f32; 4]),
}

impl Default for Easing {
    fn default() -> Self {
        Easing::Named("linear".to_string())
    }
}

impl Easing {
    /// Maps a normalised progress `t` ∈ `[0, 1]` through this easing curve.
    pub fn apply(&self, progress: f32) -> f32 {
        match self {
            Easing::Named(name) => apply_named_easing(progress, name),
            Easing::CubicBezier([x1, y1, x2, y2]) => {
                cubic_bezier_ease(progress, *x1, *y1, *x2, *y2)
            }
        }
    }
}

/// Maps a normalised progress `t` ∈ `[0, 1]` through a named easing curve or
/// CSS `cubic-bezier(x1, y1, x2, y2)` string. Unknown names fall back to linear.
pub fn apply_named_easing(t: f32, easing: &str) -> f32 {
    let trimmed = easing.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("cubic-bezier(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').collect();
        if parts.len() == 4 {
            let parsed: Option<Vec<f32>> = parts
                .iter()
                .map(|p| p.trim().parse::<f32>().ok().filter(|v| v.is_finite()))
                .collect();
            if let Some(nums) = parsed {
                return cubic_bezier_ease(t, nums[0], nums[1], nums[2], nums[3]);
            }
        }
    }
    match lower.as_str() {
        "ease_in" | "ease-in" => t * t,
        "ease_out" | "ease-out" => t * (2.0 - t),
        "ease_in_out" | "ease-in-out" => t * t * (3.0 - 2.0 * t),
        _ => t, // "linear" or unknown
    }
}

/// Evaluates a CSS-style `cubic-bezier(x1, y1, x2, y2)` easing curve with fixed
/// endpoints P0=(0,0) and P3=(1,1).
pub fn cubic_bezier_ease(t: f32, x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let bezier = |s: f32, c1: f32, c2: f32| {
        let u = 1.0 - s;
        3.0 * u * u * s * c1 + 3.0 * u * s * s * c2 + s * s * s
    };
    let bezier_dx = |s: f32, c1: f32, c2: f32| {
        let u = 1.0 - s;
        3.0 * u * u * c1 + 6.0 * u * s * (c2 - c1) + 3.0 * s * s * (1.0 - c2)
    };
    let mut s = t;
    for _ in 0..8 {
        let x = bezier(s, x1, x2) - t;
        if x.abs() < 1e-5 {
            break;
        }
        let dx = bezier_dx(s, x1, x2);
        if dx.abs() < 1e-6 {
            break;
        }
        s = (s - x / dx).clamp(0.0, 1.0);
    }
    bezier(s, y1, y2)
}

/// Resolves the eased progress for a keyframe segment from a raw JSON value.
fn apply_keyframe_easing(progress: f32, easing: Option<&serde_json::Value>) -> f32 {
    match easing {
        Some(serde_json::Value::String(s)) => apply_named_easing(progress, s),
        Some(serde_json::Value::Array(arr)) if arr.len() == 4 => {
            let x1 = arr[0].as_f64().unwrap_or(0.0) as f32;
            let y1 = arr[1].as_f64().unwrap_or(0.0) as f32;
            let x2 = arr[2].as_f64().unwrap_or(0.0) as f32;
            let y2 = arr[3].as_f64().unwrap_or(0.0) as f32;
            cubic_bezier_ease(progress, x1, y1, x2, y2)
        }
        _ => progress,
    }
}

/// Minimum keyframe segment span used to avoid division by zero when two
/// keyframes share (or nearly share) the same timestamp.
const MIN_KEYFRAME_SPAN: f32 = 0.0001;

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + t * (b - a)
}

/// Recursively scans any JSON value and pre-sorts keyframe arrays by `"time"`.
pub fn sort_value_keyframes(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::Array(arr) => {
            if !arr.is_empty() && arr[0].is_object() && arr[0].get("time").is_some() {
                arr.sort_by(|a, b| {
                    let t_a = a.get("time").and_then(|t| t.as_f64()).unwrap_or(0.0);
                    let t_b = b.get("time").and_then(|t| t.as_f64()).unwrap_or(0.0);
                    t_a.partial_cmp(&t_b).unwrap_or(std::cmp::Ordering::Equal)
                });
            } else {
                for item in arr {
                    sort_value_keyframes(item);
                }
            }
        }
        serde_json::Value::Object(obj) => {
            for (_, v) in obj {
                sort_value_keyframes(v);
            }
        }
        _ => {}
    }
}

/// Shared keyframe-interpolation core behind [`evaluate_float`],
/// [`evaluate_vec2`], and [`evaluate_vec4`].
fn evaluate_keyframes<T: Copy>(
    arr: &[serde_json::Value],
    clip_time: f32,
    parse_value: impl Fn(&serde_json::Value) -> Option<T>,
    lerp_t: impl Fn(T, T, f32) -> T,
) -> Option<T> {
    if arr.is_empty() || !arr[0].is_object() || arr[0].get("time").is_none() {
        return None;
    }
    let get_kf = |item: &serde_json::Value| -> Option<(f32, T)> {
        let t = item.get("time")?.as_f64()? as f32;
        let v = parse_value(item.get("value")?)?;
        Some((t, v))
    };

    if arr.len() == 1 {
        return get_kf(&arr[0]).map(|(_, v)| v);
    }

    if let Some((t0, v0)) = get_kf(&arr[0]) {
        if clip_time <= t0 {
            return Some(v0);
        }
    }
    if let Some((tn, vn)) = get_kf(&arr[arr.len() - 1]) {
        if clip_time >= tn {
            return Some(vn);
        }
    }

    for i in 0..arr.len() - 1 {
        if let (Some((t1, v1)), Some((t2, v2))) = (get_kf(&arr[i]), get_kf(&arr[i + 1])) {
            if clip_time >= t1 && clip_time <= t2 {
                let raw = (clip_time - t1) / (t2 - t1).max(MIN_KEYFRAME_SPAN);
                let progress = apply_keyframe_easing(raw, arr[i].get("easing"));
                return Some(lerp_t(v1, v2, progress));
            }
        }
    }
    None
}

/// Evaluates a JSON value as a single `f32`.
pub fn evaluate_float(value: &serde_json::Value, ctx: EvalContext, default: f32) -> f32 {
    if value.is_null() {
        return default;
    }
    if let Some(num) = value.as_f64() {
        return num as f32;
    }
    if let Some(b) = value.as_bool() {
        return if b { 1.0 } else { 0.0 };
    }
    if let Some(expr_str) = extract_expression(value) {
        return evaluate_simple_expression(expr_str, ctx, default);
    }
    if let Some(arr) = value.as_array() {
        let parse = |v: &serde_json::Value| {
            v.as_f64()
                .map(|n| n as f32)
                .or_else(|| v.as_bool().map(|b| if b { 1.0 } else { 0.0 }))
        };
        if let Some(v) = evaluate_keyframes(arr, ctx.clip_time, parse, lerp) {
            return v;
        }
    }
    let key = value.to_string();
    warn_expression_once(&key, || {
        format!(
            "Could not evaluate {} as a number; using default {}",
            key, default
        )
    });
    default
}

/// Splits a string on commas not nested inside parentheses or brackets.
pub fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth: i32 = 0;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

fn extract_expression(value: &serde_json::Value) -> Option<&str> {
    value.as_object()?.get("expression")?.as_str()
}

fn evaluate_bracketed_vec<const N: usize>(
    expr_str: &str,
    ctx: EvalContext,
    default: [f32; N],
) -> Option<[f32; N]> {
    let inner = expr_str.strip_prefix('[')?.strip_suffix(']')?;
    let parts = split_top_level_commas(inner);
    if parts.len() != N {
        return None;
    }
    Some(std::array::from_fn(|i| {
        evaluate_simple_expression(parts[i].trim(), ctx, default[i])
    }))
}

fn evaluate_vec<const N: usize>(
    value: &serde_json::Value,
    ctx: EvalContext,
    default: [f32; N],
    label: &str,
) -> [f32; N] {
    if value.is_null() {
        return default;
    }
    if let Some(arr) = value.as_array() {
        let parse = |v_val: &serde_json::Value| -> Option<[f32; N]> {
            if let Some(v_arr) = v_val.as_array() {
                if v_arr.len() != N {
                    return None;
                }
                let mut out = [0.0f32; N];
                for (dst, elem) in out.iter_mut().zip(v_arr.iter()) {
                    *dst = elem.as_f64()? as f32;
                }
                Some(out)
            } else {
                v_val.as_f64().map(|n| [n as f32; N])
            }
        };
        let lerp_n =
            |a: [f32; N], b: [f32; N], t: f32| std::array::from_fn(|i| lerp(a[i], b[i], t));
        if let Some(v) = evaluate_keyframes(arr, ctx.clip_time, parse, lerp_n) {
            return v;
        }
        if arr.len() == N {
            return std::array::from_fn(|i| evaluate_float(&arr[i], ctx, default[i]));
        }
    }
    if let Some(num) = value.as_f64() {
        return [num as f32; N];
    }
    if let Some(expr_str) = extract_expression(value) {
        if let Some(v) = evaluate_bracketed_vec(expr_str, ctx, default) {
            return v;
        }
        let s = evaluate_simple_expression(expr_str, ctx, default[0]);
        return [s; N];
    }
    let key = value.to_string();
    warn_expression_once(&key, || {
        format!(
            "Could not evaluate {} as a {}; using default {:?}",
            key, label, default
        )
    });
    default
}

/// Evaluates a JSON value as an `[f32; 2]` vector.
/// Supports literal `[x, y]`, per-element dynamic values, scalar broadcast,
/// keyframe arrays, and bracketed expressions `"[exprX, exprY]"`.
pub fn evaluate_vec2(value: &serde_json::Value, ctx: EvalContext, default: [f32; 2]) -> [f32; 2] {
    evaluate_vec(value, ctx, default, "vec2")
}

/// Evaluates a JSON value as an `[f32; 3]` vector.
pub fn evaluate_vec3(value: &serde_json::Value, ctx: EvalContext, default: [f32; 3]) -> [f32; 3] {
    evaluate_vec(value, ctx, default, "vec3")
}

/// Evaluates an optional scale value (scalar or `[sx, sy]`).
pub fn evaluate_scale_vec2(
    value: Option<&serde_json::Value>,
    ctx: EvalContext,
    default: [f32; 2],
) -> [f32; 2] {
    match value {
        Some(v) => evaluate_vec2(v, ctx, default),
        None => default,
    }
}

/// Evaluates a JSON value as an `[f32; 4]` vector (e.g. RGBA color).
/// Supports literal/per-element 4-element arrays, scalar broadcast, keyframe
/// arrays, and bracketed expressions `"[r, g, b, a]"`.
pub fn evaluate_vec4(value: &serde_json::Value, ctx: EvalContext, default: [f32; 4]) -> [f32; 4] {
    evaluate_vec(value, ctx, default, "vec4")
}

/// Evaluates a JSON value as padding: `[top, right, bottom, left]`.
pub fn evaluate_padding(
    value: &serde_json::Value,
    ctx: EvalContext,
    default: [f32; 4],
) -> [f32; 4] {
    if value.is_null() {
        return default;
    }
    if let Some(arr) = value.as_array() {
        if arr.len() == 4 {
            return [
                evaluate_float(&arr[0], ctx, 0.0),
                evaluate_float(&arr[1], ctx, 0.0),
                evaluate_float(&arr[2], ctx, 0.0),
                evaluate_float(&arr[3], ctx, 0.0),
            ];
        } else if arr.len() == 2 {
            let v = evaluate_float(&arr[0], ctx, 0.0);
            let h = evaluate_float(&arr[1], ctx, 0.0);
            return [v, h, v, h];
        }
    }
    let p = evaluate_float(value, ctx, default[0]);
    [p, p, p, p]
}

// ---------------------------------------------------------------------------
// Expression compilation cache & per-thread reusable eval context
// ---------------------------------------------------------------------------

/// Cap on compiled expressions cached in memory so long-running `render serve`
/// processes cannot leak unbounded memory across distinct client specs.
const MAX_EXPR_CACHE_ENTRIES: usize = 4096;

static EXPR_CACHE: OnceLock<Mutex<HashMap<String, evalexpr::Node>>> = OnceLock::new();

thread_local! {
    /// Expressions already warned about on this render thread, cleared at the
    /// start of each render by [`reset_expression_warnings`].
    static WARNED_EXPRS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());

    /// Reusable `evalexpr` context pre-populated with all built-in functions
    /// and constants. Mutating only the 5 frame/clip variables in place avoids
    /// cloning the entire function table on every expression evaluation.
    static THREAD_EVAL_CTX: RefCell<HashMapContext> = RefCell::new(build_base_context());
}

/// Clears this thread's warned-expressions set at the start of each render.
pub fn reset_expression_warnings() {
    WARNED_EXPRS.with(|w| w.borrow_mut().clear());
}

fn warn_expression_once(expr: &str, message: impl FnOnce() -> String) {
    WARNED_EXPRS.with(|w| {
        let mut warned = w.borrow_mut();
        if !warned.contains(expr) {
            warned.insert(expr.to_string());
            log::warn!("{}", message());
        }
    });
}

fn get_float_helper(val: &evalexpr::Value) -> Result<f64, evalexpr::EvalexprError> {
    if let Ok(f) = val.as_float() {
        Ok(f)
    } else if let Ok(i) = val.as_int() {
        Ok(i as f64)
    } else {
        Err(evalexpr::EvalexprError::expected_number(val.clone()))
    }
}

fn build_base_context() -> HashMapContext {
    let mut context = HashMapContext::new();
    let _ = context.set_value("pi".into(), (std::f64::consts::PI).into());
    let _ = context.set_function(
        "pi".into(),
        evalexpr::Function::new(|_argument| Ok(evalexpr::Value::Float(std::f64::consts::PI))),
    );
    let _ = context.set_function(
        "sin".into(),
        evalexpr::Function::new(|arg| Ok(evalexpr::Value::Float(get_float_helper(arg)?.sin()))),
    );
    let _ = context.set_function(
        "cos".into(),
        evalexpr::Function::new(|arg| Ok(evalexpr::Value::Float(get_float_helper(arg)?.cos()))),
    );
    let _ = context.set_function(
        "tan".into(),
        evalexpr::Function::new(|arg| Ok(evalexpr::Value::Float(get_float_helper(arg)?.tan()))),
    );
    let _ = context.set_function(
        "abs".into(),
        evalexpr::Function::new(|arg| Ok(evalexpr::Value::Float(get_float_helper(arg)?.abs()))),
    );
    let _ = context.set_function(
        "sqrt".into(),
        evalexpr::Function::new(|arg| Ok(evalexpr::Value::Float(get_float_helper(arg)?.sqrt()))),
    );
    let _ = context.set_function(
        "pow".into(),
        evalexpr::Function::new(|arg| {
            let tuple = arg.as_tuple()?;
            if tuple.len() != 2 {
                return Err(evalexpr::EvalexprError::CustomMessage(format!(
                    "pow expects exactly 2 arguments, got {}",
                    tuple.len()
                )));
            }
            Ok(evalexpr::Value::Float(
                get_float_helper(&tuple[0])?.powf(get_float_helper(&tuple[1])?),
            ))
        }),
    );
    let _ = context.set_function(
        "min".into(),
        evalexpr::Function::new(|arg| {
            let tuple = arg.as_tuple()?;
            if tuple.len() != 2 {
                return Err(evalexpr::EvalexprError::CustomMessage(format!(
                    "min expects exactly 2 arguments, got {}",
                    tuple.len()
                )));
            }
            Ok(evalexpr::Value::Float(
                get_float_helper(&tuple[0])?.min(get_float_helper(&tuple[1])?),
            ))
        }),
    );
    let _ = context.set_function(
        "max".into(),
        evalexpr::Function::new(|arg| {
            let tuple = arg.as_tuple()?;
            if tuple.len() != 2 {
                return Err(evalexpr::EvalexprError::CustomMessage(format!(
                    "max expects exactly 2 arguments, got {}",
                    tuple.len()
                )));
            }
            Ok(evalexpr::Value::Float(
                get_float_helper(&tuple[0])?.max(get_float_helper(&tuple[1])?),
            ))
        }),
    );
    let _ = context.set_function(
        "clamp".into(),
        evalexpr::Function::new(|arg| {
            let tuple = arg.as_tuple()?;
            if tuple.len() != 3 {
                return Err(evalexpr::EvalexprError::CustomMessage(format!(
                    "clamp expects exactly 3 arguments (x, min, max), got {}",
                    tuple.len()
                )));
            }
            let x = get_float_helper(&tuple[0])?;
            let lo = get_float_helper(&tuple[1])?;
            let hi = get_float_helper(&tuple[2])?;
            Ok(evalexpr::Value::Float(x.max(lo).min(hi)))
        }),
    );
    context
}

/// Evaluates a single math expression string via `evalexpr`.
pub fn evaluate_simple_expression(expr: &str, ctx: EvalContext, default: f32) -> f32 {
    let cleaned_expr = expr
        .replace("comp.width", "comp_width")
        .replace("comp.height", "comp_height")
        .replace("clip.time", "clip_time")
        .replace("clip.duration", "clip_duration");

    let cache = EXPR_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let compiled = {
        let mut cache_guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(node) = cache_guard.get(&cleaned_expr) {
            Some(node.clone())
        } else {
            match evalexpr::build_operator_tree(&cleaned_expr) {
                Ok(node) => {
                    if cache_guard.len() >= MAX_EXPR_CACHE_ENTRIES {
                        cache_guard.clear();
                    }
                    cache_guard.insert(cleaned_expr.clone(), node.clone());
                    Some(node)
                }
                Err(e) => {
                    warn_expression_once(&cleaned_expr, || {
                        format!(
                            "Expression '{}' failed to parse: {}. Falling back to plain-number parsing / the default value",
                            expr, e
                        )
                    });
                    None
                }
            }
        }
    };

    if let Some(node) = compiled {
        let eval_res = THREAD_EVAL_CTX.with(|cell| {
            let mut context = cell.borrow_mut();
            let _ = context.set_value("time".into(), (ctx.time as f64).into());
            let _ = context.set_value("clip_time".into(), (ctx.clip_time as f64).into());
            let _ = context.set_value("clip_duration".into(), (ctx.duration as f64).into());
            let _ = context.set_value("comp_width".into(), (ctx.width as i64).into());
            let _ = context.set_value("comp_height".into(), (ctx.height as i64).into());
            node.eval_with_context(&*context)
        });
        match eval_res {
            Ok(evalexpr::Value::Float(result)) => return result as f32,
            Ok(evalexpr::Value::Int(result)) => return result as f32,
            Ok(other) => warn_expression_once(&cleaned_expr, || {
                format!(
                    "Expression '{}' returned non-numeric value {:?}; using the default value",
                    expr, other
                )
            }),
            Err(e) => warn_expression_once(&cleaned_expr, || {
                format!(
                    "Expression '{}' failed to evaluate: {}. Using the default value",
                    expr, e
                )
            }),
        }
    }

    expr.parse::<f32>().unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    #[test]
    fn clamp_min_max_are_available() {
        let ctx = EvalContext::clip_only(0.0, 1.0, 100, 100);
        assert!(approx(
            evaluate_simple_expression("clamp(5.0, 0.0, 1.0)", ctx, -999.0),
            1.0
        ));
        assert!(approx(
            evaluate_simple_expression("clamp(-5.0, 0.0, 1.0)", ctx, -999.0),
            0.0
        ));
        assert!(approx(
            evaluate_simple_expression("clamp(0.3, 0.0, 1.0)", ctx, -999.0),
            0.3
        ));
        assert!(approx(
            evaluate_simple_expression("min(3, 2.0)", ctx, -999.0),
            2.0
        ));
        assert!(approx(
            evaluate_simple_expression("max(3, 2.0)", ctx, -999.0),
            3.0
        ));
    }

    #[test]
    fn time_variable_uses_absolute_timeline() {
        let ctx = EvalContext::new(4.0, 1.0, 5.0, 100, 100);
        let v = serde_json::json!({ "expression": "time" });
        assert!(
            approx(evaluate_float(&v, ctx, 0.0), 4.0),
            "time should be absolute"
        );
        let v2 = serde_json::json!({ "expression": "clip_time" });
        assert!(
            approx(evaluate_float(&v2, ctx, 0.0), 1.0),
            "clip_time should be relative"
        );
    }

    #[test]
    fn keyframe_easing_is_applied() {
        let ctx = EvalContext::clip_only(0.5, 1.0, 100, 100);
        let kf = serde_json::json!([
            { "time": 0.0, "value": 0.0, "easing": "ease_in" },
            { "time": 1.0, "value": 1.0 }
        ]);
        let v = evaluate_float(&kf, ctx, 0.0);
        assert!(
            approx(v, 0.25),
            "ease_in at midpoint should be 0.25, got {v}"
        );

        let kf_lin = serde_json::json!([
            { "time": 0.0, "value": 0.0 },
            { "time": 1.0, "value": 1.0 }
        ]);
        assert!(approx(evaluate_float(&kf_lin, ctx, 0.0), 0.5));
    }

    #[test]
    fn keyframe_cubic_bezier_easing() {
        let ctx = EvalContext::clip_only(0.5, 1.0, 100, 100);
        let kf = serde_json::json!([
            { "time": 0.0, "value": 0.0, "easing": [0.0, 0.0, 1.0, 1.0] },
            { "time": 1.0, "value": 10.0 }
        ]);
        let v = evaluate_float(&kf, ctx, 0.0);
        assert!(
            approx(v, 5.0),
            "linear bezier at midpoint should be 5.0, got {v}"
        );

        let kf_css = serde_json::json!([
            { "time": 0.0, "value": 0.0, "easing": "cubic-bezier(0.22, 1.0, 0.36, 1.0)" },
            { "time": 1.0, "value": 10.0 }
        ]);
        let v_css = evaluate_float(&kf_css, ctx, 0.0);
        let expected = cubic_bezier_ease(0.5, 0.22, 1.0, 0.36, 1.0) * 10.0;
        assert!(
            approx(v_css, expected) && v_css > 7.5,
            "ease-out cubic-bezier string should match numeric bezier (got {v_css}, expected {expected})"
        );

        // Malformed or non-finite cubic-bezier strings must fall back to linear.
        assert!(approx(
            apply_named_easing(0.25, "cubic-bezier(0.2, bad, 0.5, 0.8, 1.0)"),
            0.25
        ));
        assert!(approx(
            apply_named_easing(0.25, "cubic-bezier(NaN, 0.0, 1.0, 1.0)"),
            0.25
        ));
        assert!(approx(
            apply_named_easing(0.25, "cubic-bezier(0.2, 0.4, 0.6)"),
            0.25
        ));
    }

    #[test]
    fn vec2_and_vec4_support_expressions_and_per_element_dynamic() {
        let ctx = EvalContext::clip_only(0.5, 1.0, 100, 100);
        let v2 = serde_json::json!({ "expression": "[min(2, 3), max(1, 4)]" });
        let out2 = evaluate_vec2(&v2, ctx, [-1.0, -1.0]);
        assert!(approx(out2[0], 2.0) && approx(out2[1], 4.0), "got {out2:?}");

        let v2_elem = serde_json::json!([{ "expression": "clip_time * 10.0" }, 20.0]);
        let out2e = evaluate_vec2(&v2_elem, ctx, [0.0, 0.0]);
        assert!(
            approx(out2e[0], 5.0) && approx(out2e[1], 20.0),
            "got {out2e:?}"
        );

        let v4 = serde_json::json!({ "expression": "[clip_time, 0.25, 0.5, 1.0]" });
        let out4 = evaluate_vec4(&v4, ctx, [0.0; 4]);
        assert!(
            approx(out4[0], 0.5)
                && approx(out4[1], 0.25)
                && approx(out4[2], 0.5)
                && approx(out4[3], 1.0),
            "got {out4:?}"
        );
    }

    #[test]
    fn split_top_level_commas_ignores_nested() {
        assert_eq!(split_top_level_commas("a, b"), vec!["a", " b"]);
        assert_eq!(
            split_top_level_commas("clamp(x, 0, 1), y"),
            vec!["clamp(x, 0, 1)", " y"]
        );
        assert_eq!(
            split_top_level_commas("f(g(1,2), 3), h"),
            vec!["f(g(1,2), 3)", " h"]
        );
    }
}
