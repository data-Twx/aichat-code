//! Faux modèle local pour les tests du harnais : aucune API ni configuration utilisateur.
use bytes::Bytes;
use http::Response;
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::{collections::VecDeque, convert::Infallible, sync::Arc};
use tokio::{net::TcpListener, task::JoinHandle};

pub struct FauxModele {
    pub port: u16,
    pub requetes: Arc<Mutex<Vec<Value>>>,
    pub requete_bloquee: Arc<tokio::sync::Notify>,
    serveur: JoinHandle<()>,
}

impl Drop for FauxModele {
    fn drop(&mut self) {
        self.serveur.abort();
    }
}

impl FauxModele {
    pub async fn demarrer(reponses: Vec<Value>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requetes = Arc::new(Mutex::new(Vec::new()));
        let partage = requetes.clone();
        let reponses = Arc::new(Mutex::new(VecDeque::from(reponses)));
        let requete_bloquee = Arc::new(tokio::sync::Notify::new());
        let signal = requete_bloquee.clone();
        let serveur = tokio::spawn(async move {
            let mut connexions = tokio::task::JoinSet::new();
            loop {
                let stream = tokio::select! {
                    resultat = listener.accept() => match resultat {
                        Ok((stream, _)) => stream,
                        Err(_) => break,
                    },
                    _ = connexions.join_next(), if !connexions.is_empty() => continue,
                };
                let requetes = partage.clone();
                let reponses = reponses.clone();
                let signal = signal.clone();
                connexions.spawn(async move {
                    let service = service_fn(move |req: http::Request<Incoming>| {
                        let requetes = requetes.clone();
                        let reponses = reponses.clone();
                        let signal = signal.clone();
                        async move {
                            let body = req.into_body().collect().await.unwrap().to_bytes();
                            let body: Value = serde_json::from_slice(&body).unwrap();
                            requetes.lock().push(body);
                            let reponse = reponses.lock().pop_front()
                                .unwrap_or_else(|| json!({"error":{"message":"Aucune réponse synthétique restante"}}));
                            if reponse.get("__attente").and_then(Value::as_bool) == Some(true) {
                                signal.notify_one();
                                std::future::pending::<()>().await;
                            }
                            Ok::<_, Infallible>(Response::builder().status(200)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(reponse.to_string()))).unwrap())
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service).await;
                });
            }
        });
        Self { port, requetes, requete_bloquee, serveur }
    }
}

pub fn reponse_texte(texte: &str) -> Value {
    json!({"choices":[{"message":{"role":"assistant", "content":texte}}]})
}

pub fn reponse_outils(appels: Vec<(&str, &str, Value)>) -> Value {
    let appels: Vec<Value> = appels.into_iter().map(|(id, nom, args)| json!({
        "id":id, "type":"function", "function":{"name":nom,"arguments":args.to_string()}
    })).collect();
    json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":appels}}]})
}
