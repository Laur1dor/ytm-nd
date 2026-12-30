//! Offline station art. The sync service never loads rendering dependencies.
use anyhow::{Context, Result, ensure};
use fontdue::Font;
use jpeg_encoder::{ColorType, Encoder};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

const SIDE: usize = 256;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Station {
    id: String,
    title: String,
    genre: String,
    #[serde(default)]
    before: Option<String>,
    #[serde(default)]
    before_url: Option<String>,
    #[serde(default)]
    url: Option<String>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    before_url: Option<String>,
    url: Option<String>,
}

fn clean(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn plan(stations: &[Station]) -> Result<Vec<Record>> {
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    let mut out = Vec::new();
    for s in stations {
        ensure!(
            !s.id.is_empty()
                && s.id.len() <= 96
                && s.id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                && ids.insert(s.id.to_ascii_lowercase()),
            "invalid or duplicate ID"
        );
        let (title, genre) = (clean(&s.title), clean(&s.genre));
        ensure!(
            [&title, &genre]
                .iter()
                .all(|x| !x.is_empty() && !x.contains('·') && !x.chars().any(char::is_control)),
            "expected one title and genre for {}",
            s.id
        );
        let name = format!("{title} · {genre}");
        ensure!(
            name.chars().count() <= 96 && names.insert(name.to_lowercase()),
            "duplicate or long name: {name}"
        );
        ensure!(
            s.before.is_some() == s.before_url.is_some() && (s.url.is_none() || s.before.is_some()),
            "provide before and beforeUrl together for {}",
            s.id
        );
        out.push(Record {
            id: s.id.clone(),
            name,
            before: s.before.clone(),
            before_url: s.before_url.clone(),
            url: s.url.clone(),
        });
    }
    Ok(out)
}

fn initials(name: &str, accept: impl Fn(char) -> bool) -> String {
    let tokens: Vec<String> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|x| !x.is_empty())
        .map(|w| {
            w.to_uppercase()
                .chars()
                .filter(|c| accept(*c))
                .collect::<String>()
        })
        .filter(|w| {
            !w.is_empty()
                && !matches!(
                    w.as_str(),
                    "RADIO"
                        | "РАДИО"
                        | "FM"
                        | "ФМ"
                        | "THE"
                        | "LIVE"
                        | "RU"
                        | "ONLINE"
                        | "HD"
                        | "AAC"
                )
        })
        .collect();
    let words = if tokens.len() > 1 && matches!(tokens[0].as_str(), "РЕКОРД" | "RECORD" | "101")
    {
        &tokens[1..]
    } else {
        &tokens
    };
    match words {
        [] => "FM".into(),
        [a] if a.chars().count() <= 3 => a.clone(),
        [a] => a.chars().take(2).collect(),
        [a, b, ..] => [a.chars().next().unwrap(), b.chars().next().unwrap()]
            .iter()
            .collect(),
    }
}

fn seed(text: &str) -> u32 {
    text.bytes()
        .fold(13u32, |h, v| h.wrapping_mul(31).wrapping_add(v.into()))
}

// A colour family per genre, with a different dial and hue for each station.
fn hue(g: &str) -> f32 {
    match g {
        "Хип-хоп" | "Рэп" | "R&B" | "Фонк" => 301.,
        "Рок" | "Метал" | "Панк" | "Инди" => 6.,
        "Лаунж" | "Чилаут" | "Эмбиент" | "Лоу-фай" => 171.,
        "Классика" | "Джаз" | "Соул" | "Блюз" => 32.,
        "Новости" | "Разговорное" | "Спорт" => 214.,
        "Поп" | "Хиты" | "Диско" => 336.,
        "Хаус" | "Электроника" | "Техно" | "Транс" => 253.,
        _ => (seed(g) % 360) as f32,
    }
}

fn colour(angle: f32) -> [f32; 3] {
    [0., 4., 2.].map(|n| (((angle / 60. + n).rem_euclid(6.) - 3.).abs() - 1.).clamp(0., 1.))
}
fn render(st: &Station, font: &Font) -> Result<Vec<u8>> {
    let id = seed(&st.id);
    let angle = hue(&st.genre) + (id % 37) as f32 - 18.;
    let main = colour(angle);
    let highlight = colour(angle + if id & 64 == 0 { 54. } else { -44. });
    let mut buf = vec![0; SIDE * SIDE * 3];
    let radius = 1.02 + ((id / 17) % 25) as f32 / 160.;
    let side = if id & 512 == 0 { 1. } else { -1. };
    let phase = ((id >> 15) % 150) as f32 * 0.03;
    for j in 0..SIDE {
        let y = (j as f32 + 0.5) * 2. / SIDE as f32 - 1.;
        for i in 0..SIDE {
            let x = (i as f32 + 0.5) * 2. / SIDE as f32 - 1.;
            let d = (x * x + y * y).sqrt();
            let edge = (1. - (d - radius).abs() * 3.5).clamp(0., 1.);
            let outer = ((d * 105.).sin() + 1.) * edge * 0.026;
            let glow =
                (1. - ((x - 0.82 * side).powi(2) + (y + 0.86).powi(2)).sqrt() * 0.62).clamp(0., 1.);
            let base = (0.29 + (0.16 * y - 0.23 * x * side) + edge * 0.29).clamp(0.15, 0.80);
            // Small radio dial ticks, leaving the central letters legible at 40 px.
            let mut tick = 0.;
            if (0.68..=0.92).contains(&d) && y < -0.48 {
                let t = x.atan2(-y);
                let a = (t / 0.13).round();
                let r = if a.abs() < 0.5 {
                    0.70
                } else if (a as i32) % 3 == 0 {
                    0.75
                } else {
                    0.785
                };
                if a.abs() <= 6. && d >= r && d <= 0.855 {
                    tick = (1.75 - (t - a * 0.13).abs() * 105.).clamp(0., 1.)
                        * if a.abs() < 0.5 { 1. } else { 0.57 };
                }
            }
            if (0.41..=0.77).contains(&y) && x.abs() < 0.46 {
                let a = (x / 0.084).round();
                let h = 0.042 + 0.103 * (a * 1.41 + phase).sin().abs();
                let t = ((x - a * 0.084).powi(2) + ((y - 0.585).abs() - h + 0.023).max(0.).powi(2))
                    .sqrt();
                tick = (0.025 - t).mul_add(124., 0.5).clamp(0., 1.) * 0.86;
            }
            for k in 0..3 {
                let dark = [10., 14., 28.][k];
                let v = dark + main[k] * 210. * base + glow * highlight[k] * 175. + outer * 255.;
                let v = v * (1. - tick) + tick * 250.;
                buf[(j * SIDE + i) * 3 + k] = v.round().clamp(0., 255.) as u8;
            }
        }
    }
    let text = initials(&st.title, |c| font.lookup_glyph_index(c) != 0);
    let width: f32 = text
        .chars()
        .map(|c| font.metrics(c, 100.).advance_width)
        .sum();
    let px = (16800. / width.max(1.)).min(124.);
    let runs: Vec<_> = text.chars().map(|c| font.rasterize(c, px)).collect();
    let total: f32 = runs.iter().map(|(m, _)| m.advance_width).sum();
    let top = runs
        .iter()
        .map(|(m, _)| m.height as i32 + m.ymin)
        .max()
        .context("missing initials")?;
    let bottom = runs.iter().map(|(m, _)| m.ymin).min().unwrap();
    let baseline = 121 + (top + bottom) / 2;
    let mut cursor = (SIDE as f32 - total) * 0.5;
    for (m, alpha) in runs {
        for y in 0..m.height {
            let py = baseline - m.ymin - m.height as i32 + y as i32;
            for x in 0..m.width {
                let pix = cursor.round() as i32 + m.xmin + x as i32;
                if !(0..SIDE as i32).contains(&pix) || !(0..SIDE as i32).contains(&py) {
                    continue;
                }
                let a = u16::from(alpha[y * m.width + x]);
                for k in 0..3 {
                    let channel = &mut buf[(py as usize * SIDE + pix as usize) * 3 + k];
                    *channel = ((u16::from(*channel) * (255 - a) + a * 255) / 255) as u8;
                }
            }
        }
        cursor += m.advance_width;
    }
    let mut bytes = Vec::new();
    Encoder::new(&mut bytes, 86).encode(&buf, SIDE as u16, SIDE as u16, ColorType::Rgb)?;
    Ok(bytes)
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().collect();
    ensure!(
        args.len() == 4,
        "usage: radio-catalog stations.json font.ttf NEW_DIRECTORY"
    );
    let rows: Vec<Station> = serde_json::from_slice(&fs::read(&args[1])?)?;
    let manifest = plan(&rows)?;
    ensure!(!manifest.is_empty(), "empty station catalog");
    let font =
        Font::from_bytes(fs::read(&args[2])?, Default::default()).map_err(anyhow::Error::msg)?;
    let dir = Path::new(&args[3]);
    fs::create_dir(dir)?;
    let mut size = 0;
    for st in &rows {
        let bytes = render(st, &font)?;
        size += bytes.len();
        fs::write(dir.join(format!("{}.jpg", st.id)), bytes)?;
    }
    fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    println!(
        "{} validated names, {} bytes of local artwork",
        rows.len(),
        size
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn s(id: &str, title: &str) -> Station {
        Station {
            id: id.into(),
            title: title.into(),
            genre: "Рок".into(),
            before: None,
            before_url: None,
            url: None,
        }
    }
    #[test]
    fn no_overwrites_or_ambiguous_names() {
        for items in [
            vec![s("../x", "ok")],
            vec![s("x", "ok"), s("X", "new")],
            vec![s("a", "One"), s("b", "one ")],
            vec![s("x", "вложение · жанр")],
        ] {
            assert!(plan(&items).is_err());
        }
        assert_eq!(
            plan(&[s("x", " Artist   FM ")]).unwrap()[0].name,
            "Artist FM · Рок"
        );
    }
    #[test]
    fn guarded_plan_retains_expected_state() {
        let mut st = s("one", "Radio");
        st.before = Some("old".into());
        assert!(plan(std::slice::from_ref(&st)).is_err());
        st.before_url = Some("https://old.example/live".into());
        let serialized = serde_json::to_value(plan(&[st]).unwrap()).unwrap();
        assert_eq!(serialized[0]["before"], "old");
        assert_eq!(serialized[0]["beforeUrl"], "https://old.example/live");
        assert_eq!(serialized[0]["url"], serde_json::Value::Null);
    }

    #[test]
    fn monograms() {
        for (t, want) in [
            ("Радио Рекорд Брейкс", "БР"),
            ("DFM", "DFM"),
            ("Classic Rock FM", "CR"),
            ("101.ru House", "HO"),
            ("Radio", "FM"),
        ] {
            assert_eq!(initials(t, |_| true), want);
        }
    }
}
