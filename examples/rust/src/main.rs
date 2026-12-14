// A tiny, dependency-free example for offline Cargo runs.
fn main() {
    let routes: Vec<(&str, u32)> = include_str!("../distances.txt")
        .lines()
        .map(|line| {
            let (name, distance) = line.split_once('|').expect("name|distance");
            (name, distance.parse().expect("distance in km"))
        })
        .collect();
    let total: u32 = routes.iter().map(|(_, distance)| distance).sum();
    let longest = routes.iter().max_by_key(|route| route.1).expect("a route");
    println!("Run Any Repo • Rust");
    println!("{} routes, {total} km in total.", routes.len());
    println!("Longest route: {}.", longest.0);
}
