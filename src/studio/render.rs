//! What an email can use beyond the profile and the event: the journey,
//! audiences, products, and the links each customer gets.

use serde_json::{json, Map, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::compile::Products;
use crate::templates::{customer, Choice, Template};
use crate::Result;

/// Stand-ins, replaced with the customer's own links when the message is
/// sent, so stored messages never hold them.
pub const UNSUBSCRIBE: &str = "https://unsubscribe.pyoutreach.invalid/";
pub const PREFERENCES: &str = "https://preferences.pyoutreach.invalid/";

/// Where the message is in a journey, if it is in one.
pub struct Place<'a> {
    pub execution: Option<Uuid>,
    pub step: Option<&'a str>,
}

#[allow(clippy::too_many_arguments)]
pub async fn extras(
    pool: &PgPool,
    tenant: Uuid,
    t: &Template,
    choice: Option<&Choice>,
    customer_id: &str,
    profile: &Value,
    event: &Value,
    place: Place<'_>,
) -> Result<Value> {
    let mut more = Map::new();
    more.insert("unsubscribe_url".into(), json!(UNSUBSCRIBE));
    more.insert("preferences_url".into(), json!(PREFERENCES));
    if t.mentions("audiences") {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT audience_id FROM audience_members WHERE tenant_id=$1 AND customer_id=$2 AND is_member ORDER BY audience_id",
        )
        .bind(tenant)
        .bind(customer_id)
        .fetch_all(pool)
        .await?;
        more.insert("audiences".into(), json!(ids));
    }
    if let Some(execution) = place
        .execution
        .filter(|_| t.mentions("journey") || t.mentions("campaign"))
    {
        let found: Option<(Uuid, String, i32)> = sqlx::query_as(
            "SELECT j.id, j.name, e.version FROM executions e JOIN journeys j ON j.id=e.journey_id WHERE e.id=$1",
        )
        .bind(execution)
        .fetch_optional(pool)
        .await?;
        if let Some((id, name, version)) = found {
            more.insert(
                "journey".into(),
                json!({"id": id, "name": name, "version": version, "step": place.step}),
            );
            more.insert("campaign".into(), json!({"id": id, "name": name}));
        }
    }
    let lists = choice.map(|c| c.content.products.as_slice()).unwrap_or_default();
    if !lists.is_empty() {
        let root = json!({"event": event, "customer": customer(customer_id, profile), "vars": Value::Null});
        let mut products = Map::new();
        for p in lists {
            products.insert(p.id.clone(), json!(find(pool, tenant, p, &root).await?));
        }
        more.insert("products".into(), Value::Object(products));
    }
    Ok(Value::Object(more))
}

/// `event.items[0]["a b"].name` in `root`.
pub fn lookup<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut v = root;
    for part in path.split('.') {
        let (name, rest) = part.split_once('[').map_or((part, ""), |(n, r)| (n, r));
        if !name.is_empty() {
            v = v.get(name)?;
        }
        for index in rest.split('[').filter(|s| !s.is_empty()) {
            let index = index.trim_end_matches(']');
            v = match index.parse::<usize>() {
                Ok(i) => v.get(i)?,
                Err(_) => v.get(index.trim_matches(['"', '\'']))?,
            };
        }
    }
    Some(v)
}

/// The same few names, whatever a shop calls them.
fn normal(item: &Value) -> Option<Value> {
    let o = item.as_object()?;
    let pick = |names: &[&str]| names.iter().find_map(|n| o.get(*n).filter(|v| !v.is_null()).cloned());
    let title = pick(&["title", "name", "product_name"])?;
    let mut out = Map::new();
    out.insert("title".into(), title);
    for (to, from) in [
        ("id", &["id", "sku", "product_id"][..]),
        ("url", &["url", "link", "product_url"]),
        ("image", &["image", "image_url", "imageUrl", "picture"]),
        ("price", &["price", "amount", "unit_price"]),
        ("was", &["was", "compare_at_price", "original_price"]),
        ("currency", &["currency", "currency_code"]),
        ("quantity", &["quantity", "qty"]),
    ] {
        if let Some(v) = pick(from) {
            out.insert(to.into(), v);
        }
    }
    Some(Value::Object(out))
}

async fn find(pool: &PgPool, tenant: Uuid, p: &Products, root: &Value) -> Result<Vec<Value>> {
    let limit = p.limit.clamp(1, 12) as usize;
    if p.source == "event" {
        let list = lookup(root, &p.list).and_then(Value::as_array);
        return Ok(list.into_iter().flatten().filter_map(normal).take(limit).collect());
    }
    let wanted = match p.category_from.as_str() {
        "" => None,
        path => lookup(root, path).and_then(Value::as_str).map(str::to_string),
    };
    let fixed = Some(p.category.clone()).filter(|c| !c.is_empty());
    // Their own category first, then the email's, then the best of all.
    for category in [wanted, fixed, None]
        .into_iter()
        .enumerate()
        .filter(|(i, c)| *i == 2 || c.is_some())
        .map(|c| c.1)
    {
        let rows: Vec<Value> = sqlx::query_scalar(
            "SELECT jsonb_strip_nulls(jsonb_build_object('id', id, 'title', title, 'url', url, 'image', image, 'price', price,
                'was', was, 'currency', currency))
             FROM products WHERE tenant_id=$1 AND available AND ($2::text IS NULL OR $2 = ANY(categories))
             ORDER BY rank DESC, id LIMIT $3",
        )
        .bind(tenant)
        .bind(&category)
        .bind(limit as i64)
        .fetch_all(pool)
        .await?;
        if !rows.is_empty() {
            return Ok(rows);
        }
    }
    Ok(vec![])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_values_and_names_products_alike() {
        let root = json!({"event": {"items": [{"name": "Tea", "imageUrl": "https://x/t.png", "amount": 4.5}, {"sku": 1}], "a b": {"c": 1}}});
        assert_eq!(lookup(&root, "event.items[0].name"), Some(&json!("Tea")));
        assert_eq!(lookup(&root, "event[\"a b\"].c"), Some(&json!(1)));
        assert_eq!(lookup(&root, "event.items[5]"), None);
        let items: Vec<Value> = root["event"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(normal)
            .collect();
        assert_eq!(
            items,
            [json!({"title": "Tea", "image": "https://x/t.png", "price": 4.5})]
        );
    }
}
