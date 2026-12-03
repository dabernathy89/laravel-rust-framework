#![cfg(target_arch = "wasm32")]

use laravel::db;
use laravel::model::{create, model};
use laravel::prelude::*;
use worker::{DurableObject, Env, State, durable_object, event, wasm_bindgen};

#[model]
pub struct Note {
    pub id: i64,
    pub text: String,
}

#[laravel::input(fills = Note)]
#[validate(anyone)]
struct NewNote {
    #[validate(required)]
    text: String,
}

async fn index() -> laravel::Result<Json<Vec<Note>>> {
    Ok(Json(Note::query().order_by(Note::id.asc()).get().await?))
}

async fn store(Valid(input): Valid<NewNote>) -> laravel::Result<Json<Note>> {
    Ok(Json(create!(Note { ..input }).await?))
}

fn routes(route: &mut Router) {
    route.get("/{notebook}/notes", index);
    route.post("/{notebook}/notes", store);
}

db::migrations!(fn migrations = "database/migrations");

#[durable_object(fetch)]
#[derive(Debug)]
pub struct Notebook {
    app: Application,
}

impl DurableObject for Notebook {
    fn new(state: State, env: Env) -> Self {
        let app = Application::configure()
            .with_routing(|routing, _| {
                routing.routes(routes);
            })
            .with_migrations(migrations())
            .into_durable_object(&state, &env)
            .expect("failed to configure notebook");

        Self { app }
    }

    async fn fetch(&self, request: worker::Request) -> worker::Result<worker::Response> {
        self.app.fetch(request).await
    }
}

#[event(fetch)]
async fn fetch(request: worker::Request, env: Env, _: worker::Context) -> worker::Result<worker::Response> {
    let path = request.path();
    let Some(name) = path.split('/').nth(1).filter(|name| !name.is_empty()) else {
        return worker::Response::error("Notebook name required", 404);
    };
    env.durable_object("NOTEBOOKS")?
        .get_by_name(name)?
        .fetch_with_request(request)
        .await
}
