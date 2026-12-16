//! 排序方法的沙箱实现：替换 `Array.prototype.sort` / `toSorted` 与
//! `%TypedArray%.prototype.sort` / `toSorted`。
//!
//! 为什么必须替换：boa 0.22 用 Rust 的 `slice::sort_by` 排 JS 数组，而 JS 比较函数
//! 允许返回不一致的结果（不构成全序）。Rust 的稳定排序检测到违反全序会直接 `panic`，
//! 在沙箱线程里这条 panic 穿过解释器帧后会带崩整个抓取进程（实测 aistudio 首页脚本
//! 触发 `user-provided comparison function does not correctly implement a total order`）。
//! 浏览器对不一致比较器的结果是「实现相关但不得崩溃」，这里改用不假设全序的稳定归并排序。
//!
//! 语义按 ECMA-262：`undefined` 永远排在最后且不送进比较函数；`comparefn` 返回 NaN 按 +0
//! 处理；`Array.prototype.sort` 跳过空洞并在写回后删掉尾部空洞位，`toSorted` 与
//! TypedArray 的版本按读出空洞为 `undefined` 处理。

use std::cmp::Ordering;

use boa_engine::object::builtins::JsArray;
use boa_engine::object::FunctionObjectBuilder;
use boa_engine::{js_string, Context, JsNativeError, JsObject, JsResult, JsString, JsValue};

use super::*;

/// 安装四个排序方法的替换实现。
pub(crate) fn install_sort(context: &mut Context) {
    // Array.prototype.sort / toSorted
    if let Some(prototype) = constructor_prototype(context, "Array") {
        set_sort_method(context, &prototype, "sort", array_sort, 1);
        set_sort_method(context, &prototype, "toSorted", array_to_sorted, 1);
    }
    // 每种 TypedArray 各自的原型（`%TypedArray%` 不是全局对象，逐个构造器取更稳）。
    for name in [
        "Int8Array",
        "Uint8Array",
        "Uint8ClampedArray",
        "Int16Array",
        "Uint16Array",
        "Int32Array",
        "Uint32Array",
        "Float32Array",
        "Float64Array",
        "BigInt64Array",
        "BigUint64Array",
    ] {
        if let Some(prototype) = constructor_prototype(context, name) {
            set_sort_method(context, &prototype, "sort", typed_array_sort, 1);
            set_sort_method(context, &prototype, "toSorted", typed_array_to_sorted, 1);
        }
    }
}

fn constructor_prototype(context: &mut Context, name: &str) -> Option<JsObject> {
    context
        .global_object()
        .get(js_string!(name), context)
        .ok()
        .and_then(|value| value.as_object())
        .and_then(|constructor| {
            constructor
                .get(js_string!("prototype"), context)
                .ok()
                .and_then(|value| value.as_object())
        })
}

fn set_sort_method(
    context: &mut Context,
    prototype: &JsObject,
    name: &str,
    function: boa_engine::native_function::NativeFunctionPointer,
    length: usize,
) {
    let function = FunctionObjectBuilder::new(context.realm(), native(function))
        .name(name)
        .length(length)
        .build();
    let _ = prototype.set(JsString::from(name), function, false, context);
}

fn array_sort(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let compare = compare_function(args, context)?;
    let object = this.to_object(context)?;
    let len = length_of_array_like(&object, context)?;
    let items = collect_items(&object, len, true, context)?;
    let sorted = sort_items(items, compare, false, context)?;
    write_back(&object, len, &sorted, context)?;
    Ok(JsValue::from(object))
}

fn array_to_sorted(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let compare = compare_function(args, context)?;
    let object = this.to_object(context)?;
    let len = length_of_array_like(&object, context)?;
    // toSorted 的缺口按 undefined 读出（read-through-holes）。
    let items = collect_items(&object, len, false, context)?;
    let sorted = sort_items(items, compare, false, context)?;
    let result = JsArray::new(context)?;
    for (index, item) in sorted.into_iter().enumerate() {
        result.set(index, item, true, context)?;
    }
    Ok(JsValue::from(result))
}

fn typed_array_sort(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let compare = compare_function(args, context)?;
    let object = this.to_object(context)?;
    let len = length_of_array_like(&object, context)?;
    let items = collect_items(&object, len, false, context)?;
    let sorted = sort_items(items, compare, true, context)?;
    for (index, item) in sorted.into_iter().enumerate() {
        object.set(index, item, true, context)?;
    }
    Ok(JsValue::from(object))
}

fn typed_array_to_sorted(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let compare = compare_function(args, context)?;
    let object = this.to_object(context)?;
    let len = length_of_array_like(&object, context)?;
    let items = collect_items(&object, len, false, context)?;
    let sorted = sort_items(items, compare, true, context)?;
    // 同类型的新 TypedArray：借构造器 `new this.constructor(len)` 造出来再逐个写回。
    let constructor = object.get(js_string!("constructor"), context)?;
    let constructor = constructor.as_object().ok_or_else(|| {
        JsNativeError::typ().with_message("toSorted: this is not a typed array")
    })?;
    let result = constructor.construct(&[JsValue::from(len as f64)], None, context)?;
    for (index, item) in sorted.into_iter().enumerate() {
        result.set(index, item, true, context)?;
    }
    Ok(JsValue::from(result))
}

/// 取 `comparefn`：缺省或 undefined 返回 `None`；不可调用则抛 TypeError。
fn compare_function(args: &[JsValue], _context: &mut Context) -> JsResult<Option<JsObject>> {
    match args.first().map(JsValue::variant) {
        None | Some(boa_engine::value::JsVariant::Undefined) => Ok(None),
        Some(boa_engine::value::JsVariant::Object(object)) if object.is_callable() => {
            Ok(Some(object.clone()))
        }
        _ => Err(JsNativeError::typ()
            .with_message("The comparison function must be either a function or undefined")
            .into()),
    }
}

/// `LengthOfArrayLike`：读 `length` 再按 ToLength 折算，NaN 与负数归零。
fn length_of_array_like(object: &JsObject, context: &mut Context) -> JsResult<u64> {
    let length = object.get(js_string!("length"), context)?.to_number(context)?;
    let length = if length.is_nan() || length <= 0.0 {
        0.0
    } else if length >= 9_007_199_254_740_991.0 {
        9_007_199_254_740_991.0
    } else {
        length.trunc()
    };
    Ok(length as u64)
}

/// 读出一份待排序的元素；`skip_holes` 为真时跳过空洞（`Array.prototype.sort`）。
fn collect_items(
    object: &JsObject,
    len: u64,
    skip_holes: bool,
    context: &mut Context,
) -> JsResult<Vec<JsValue>> {
    let mut items = Vec::new();
    for index in 0..len {
        if skip_holes && !object.has_property(index, context)? {
            continue;
        }
        items.push(object.get(index, context)?);
    }
    Ok(items)
}

/// 稳定归并排序：不假设比较器满足全序，永远线性收敛，因此不一致的 JS 比较器不会 panic。
fn sort_items(
    items: Vec<JsValue>,
    compare: Option<JsObject>,
    numeric_default: bool,
    context: &mut Context,
) -> JsResult<Vec<JsValue>> {
    // undefined 永远排在最后，且不送进比较函数。
    let (mut defined, undefined_count) = items.into_iter().fold(
        (Vec::new(), 0usize),
        |(mut defined, count), item| {
            if item.is_undefined() {
                (defined, count + 1)
            } else {
                defined.push(item);
                (defined, count)
            }
        },
    );
    if defined.len() > 1 {
        merge_sort(&mut defined, &mut |x, y| {
            if let Some(compare) = &compare {
                let result = compare
                    .call(&JsValue::undefined(), &[x.clone(), y.clone()], context)?
                    .to_number(context)?;
                Ok(if result.is_nan() {
                    Ordering::Equal
                } else if result < 0.0 {
                    Ordering::Less
                } else if result > 0.0 {
                    Ordering::Greater
                } else {
                    Ordering::Equal
                })
            } else if numeric_default {
                default_numeric_compare(x, y, context)
            } else {
                let x = x.to_string(context)?;
                let y = y.to_string(context)?;
                Ok(x.cmp(&y))
            }
        })?;
    }
    for _ in 0..undefined_count {
        defined.push(JsValue::undefined());
    }
    Ok(defined)
}

/// TypedArray 的默认比较：数值升序，NaN 排最后。
fn default_numeric_compare(x: &JsValue, y: &JsValue, context: &mut Context) -> JsResult<Ordering> {
    let x = x.to_number(context)?;
    let y = y.to_number(context)?;
    Ok(match (x.is_nan(), y.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
    })
}

/// 自顶向下的稳定归并排序：每次都把较小的一侧写入结果，比较器再怪异也会推进指针。
fn merge_sort(
    items: &mut [JsValue],
    compare: &mut dyn FnMut(&JsValue, &JsValue) -> JsResult<Ordering>,
) -> JsResult<()> {
    let len = items.len();
    if len <= 1 {
        return Ok(());
    }
    let mid = len / 2;
    merge_sort(&mut items[..mid], compare)?;
    merge_sort(&mut items[mid..], compare)?;
    let left: Vec<JsValue> = items[..mid].to_vec();
    let right: Vec<JsValue> = items[mid..].to_vec();
    let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
    while i < left.len() && j < right.len() {
        // 只有右边严格更小时才取右边：稳定排序要求相等时保持原序。
        if compare(&right[j], &left[i])? == Ordering::Less {
            items[k] = right[j].clone();
            j += 1;
        } else {
            items[k] = left[i].clone();
            i += 1;
        }
        k += 1;
    }
    while i < left.len() {
        items[k] = left[i].clone();
        i += 1;
        k += 1;
    }
    while j < right.len() {
        items[k] = right[j].clone();
        j += 1;
        k += 1;
    }
    Ok(())
}

/// 写回原位排序结果：先写有效元素，再把尾部的空洞位删掉。
fn write_back(
    object: &JsObject,
    len: u64,
    sorted: &[JsValue],
    context: &mut Context,
) -> JsResult<()> {
    for (index, item) in sorted.iter().enumerate() {
        object.set(index, item.clone(), true, context)?;
    }
    for index in sorted.len() as u64..len {
        object.delete_property_or_throw(index, context)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{run_with_profile, Profile};

    fn run(script: &str) -> crate::RunOutcome {
        let html = format!("<html><body><div id='out'></div><script>{script}</script></body></html>");
        run_with_profile(&html, &Profile::for_family("chrome"))
    }

    /// 不一致的比较器（不满足全序）曾让 Rust 的 `sort_by` panic 带崩进程。
    #[test]
    fn an_inconsistent_comparator_does_not_panic() {
        let outcome = run(
            r#"
            var a = [];
            for (var i = 0; i < 80; i++) a.push(i % 17);
            a.sort(function(x, y) {
                if (x === 0) return 1;
                if (y === 0) return -1;
                if (x === 5) return -1;
                return 0;
            });
            document.getElementById('out').textContent = a.length;
            "#,
        );
        assert!(
            outcome.errors.is_empty(),
            "不该有脚本错误：{:?}",
            outcome.errors
        );
        assert_eq!(outcome.text.trim(), "80");
    }

    /// 比较器返回 NaN 按 +0 处理，undefined 永远排最后且不送进比较函数。
    #[test]
    fn sort_follows_spec_for_undefined_and_nan() {
        let outcome = run(
            r#"
            var a = [3, 1, undefined, 2];
            var seen = [];
            a.sort(function(x, y) { seen.push([x, y]); return x - y; });
            document.getElementById('out').textContent =
                JSON.stringify(a) + "|" + seen.flat().indexOf(undefined);
            "#,
        );
        assert!(
            outcome.errors.is_empty(),
            "不该有脚本错误：{:?}",
            outcome.errors
        );
        assert!(
            outcome.text.starts_with("[1,2,3,null]"),
            "实际：{}",
            outcome.text
        );
        assert!(outcome.text.ends_with("|-1"), "undefined 不该进比较函数：{}", outcome.text);
    }

    /// `Array.prototype.toSorted` 不改原数组且把空洞读成 undefined；排序仍要稳定。
    #[test]
    fn to_sorted_is_stable_and_does_not_mutate_the_source() {
        let outcome = run(
            r#"
            var a = [{k: 1, v: 'a'}, {k: 2, v: 'b'}, {k: 1, v: 'c'}];
            var b = a.toSorted(function(x, y) { return x.k - y.k; });
            document.getElementById('out').textContent =
                a.map(function(x) { return x.v; }).join('') + "|" +
                b.map(function(x) { return x.v; }).join('');
            "#,
        );
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.text.trim(), "abc|acb");
    }
}
