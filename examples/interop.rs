use rusqlite::Connection;
fn main() {
    let path = std::env::args().nth(1).unwrap();
    let key: Vec<u8> = (0..32u8).collect();
    let db = Connection::open(path).unwrap();
    db.pragma_update(None, "key", format!("x'{}'", hex::encode(key)))
        .unwrap();
    let app: String = db
        .query_row("SELECT app_name FROM sessions", [], |r| r.get(0))
        .unwrap();
    println!("rust read app_name={app}");
}
