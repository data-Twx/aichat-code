mod accueil;
mod analyse;
mod completer;
pub(crate) mod dialogue;
mod presentation;
mod saisie;
mod selection;
mod tui;
pub use accueil::run_accueil;
pub use tui::run_tui;

use crate::client::{
    call_chat_completions, call_chat_completions_live, call_chat_completions_streaming, Progres,
};
use crate::config::{
    macro_execute, AgentVariables, AssertState, Config, GlobalConfig, Input, LastMessage, Role,
    RoleLike, StateFlags,
};
use crate::utils::{
    abortable_run_with_spinner, dimmed_text, set_text,
    AbortSignal,
};

use anyhow::{anyhow, bail, Context, Result};
use fancy_regex::Regex;
use std::sync::LazyLock;

const CODEFILE_PROMPT: &str = "Tu es un générateur de fichiers de code. À partir de la description fournie, réponds uniquement avec, pour chaque fichier à créer (un seul si la description est simple, plusieurs si nécessaire, par exemple Cargo.toml et src/main.rs pour un projet Rust) : \
d’abord une ligne « FILE: <chemin relatif du fichier> », puis un seul bloc de code Markdown contenant tout le contenu du fichier. \
Répète ce motif pour chaque fichier. Aucun texte avant ni après, aucun commentaire d’explication hors du code.";

static REPL_COMMANDS: LazyLock<[ReplCommand; 45]> = LazyLock::new(|| {
    [
        ReplCommand::new(".help", "Afficher ce guide d’aide", AssertState::pass()),
        ReplCommand::new(".models", "Lister les modèles disponibles (● = actif)", AssertState::pass()),
        ReplCommand::new(".tools", "Lister les outils du rôle ou agent actif", AssertState::pass()),
        ReplCommand::new(
            ".plan",
            "Afficher le plan actif (.plan valider|effacer)",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mcp",
            "Gérer les serveurs MCP (.mcp recharger|ajouter|retirer)",
            AssertState::pass(),
        ),
        ReplCommand::new(".info", "Afficher les informations système", AssertState::pass()),
        ReplCommand::new(
            ".edit config",
            "Modifier le fichier de configuration",
            AssertState::False(StateFlags::AGENT),
        ),
        ReplCommand::new(".model", "Changer de modèle LLM", AssertState::pass()),
        ReplCommand::new(
            ".session",
            "Démarrer ou basculer vers une session",
            AssertState::False(StateFlags::SESSION_EMPTY | StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".empty session",
            "Vider les messages de la session",
            AssertState::True(StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".compress session",
            "Compresser les messages de la session",
            AssertState::True(StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".info session",
            "Afficher les informations de la session",
            AssertState::True(StateFlags::SESSION_EMPTY | StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".edit session",
            "Modifier la session active",
            AssertState::True(StateFlags::SESSION_EMPTY | StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".save session",
            "Enregistrer la session active dans un fichier",
            AssertState::True(StateFlags::SESSION_EMPTY | StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".exit session",
            "Quitter la session active",
            AssertState::True(StateFlags::SESSION_EMPTY | StateFlags::SESSION),
        ),
        ReplCommand::new(".agent", "Utiliser un agent", AssertState::bare()),
        ReplCommand::new(
            ".starter",
            "Utiliser une amorce de conversation",
            AssertState::True(StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".edit agent-config",
            "Modifier le fichier de configuration de l’agent",
            AssertState::True(StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".info agent",
            "Afficher les informations de l’agent",
            AssertState::True(StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".exit agent",
            "Quitter l’agent",
            AssertState::True(StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".rag",
            "Initialiser ou accéder à un RAG",
            AssertState::False(StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".rags",
            "Choisir un RAG existant dans une liste",
            AssertState::False(StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".edit rag-docs",
            "Ajouter ou retirer des documents d’un RAG existant",
            AssertState::TrueFalse(StateFlags::RAG, StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".rebuild rag",
            "Reconstruire le RAG après modification des documents",
            AssertState::True(StateFlags::RAG),
        ),
        ReplCommand::new(
            ".sources rag",
            "Afficher les sources citées dans la dernière requête",
            AssertState::True(StateFlags::RAG),
        ),
        ReplCommand::new(
            ".info rag",
            "Afficher les informations du RAG",
            AssertState::True(StateFlags::RAG),
        ),
        ReplCommand::new(
            ".exit rag",
            "Quitter le RAG",
            AssertState::TrueFalse(StateFlags::RAG, StateFlags::AGENT),
        ),
        ReplCommand::new(".macro", "Exécuter une macro", AssertState::pass()),
        ReplCommand::new(
            ".file",
            "Inclure des fichiers, dossiers, URL ou commandes",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".codefile",
            "Générer un fichier de code à partir d’une description et l’écrire dans le répertoire courant",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".continue",
            "Poursuivre la réponse précédente",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".regenerate",
            "Régénérer la dernière réponse",
            AssertState::pass(),
        ),
        ReplCommand::new(".copy", "Copier la dernière réponse", AssertState::pass()),
        ReplCommand::new(".set", "Modifier les réglages d’exécution", AssertState::pass()),
        ReplCommand::new(
            ".delete",
            "Supprimer des rôles, sessions, RAG ou agents",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".perm",
            "Afficher ou définir le niveau de permission d’aichat (r--, rw-, rwx-)",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".cd",
            "Changer le dossier de travail : .cd <chemin>",
            AssertState::pass(),
        ),
        ReplCommand::new(".todo", "Afficher la liste de tâches de l’agent", AssertState::pass()),
        ReplCommand::new(".diff", "Afficher les modifications du dépôt Git courant", AssertState::pass()),
        ReplCommand::new(".check", "Vérifier après chaque écriture : .check auto | <commande> | off", AssertState::pass()),
        ReplCommand::new(".auto", "Enchaîner analyse, plan puis exécution : .auto <objectif>", AssertState::pass()),
        ReplCommand::new(".memoire", "Mémoire du projet : .memoire | noter <texte> | effacer", AssertState::pass()),
        ReplCommand::new(".contexte", "Afficher une estimation du contexte transmis au modèle", AssertState::pass()),
        ReplCommand::new(
            ".undo",
            "Annuler la dernière écriture (.undo) ou tout le dernier tour (.undo tour)",
            AssertState::pass(),
        ),
        ReplCommand::new(".exit", "Quitter AIChat", AssertState::pass()),
    ]
});
static COMMAND_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(\.\S*)\s*").unwrap());
static MULTILINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^\s*:::\s*(.*)\s*:::\s*$").unwrap());

#[derive(Debug, Clone)]
pub struct ReplCommand {
    name: &'static str,
    description: &'static str,
    state: AssertState,
}

impl ReplCommand {
    fn new(name: &'static str, desc: &'static str, state: AssertState) -> Self {
        Self {
            name,
            description: desc,
            state,
        }
    }

    fn is_valid(&self, flags: StateFlags) -> bool {
        self.state.assert(flags)
    }
}

pub async fn run_repl_command(
    config: &GlobalConfig,
    abort_signal: AbortSignal,
    mut line: &str,
) -> Result<bool> {
    if let Ok(Some(captures)) = MULTILINE_RE.captures(line) {
        if let Some(text_match) = captures.get(1) {
            line = text_match.as_str();
        }
    }
    match parse_command(line) {
        Some((cmd, args)) => match cmd {
            ".help" => dump_repl_help(config),
            ".tools" => println!("{}", tools_help(config)),
            ".mcp" => println!("{}", crate::mcp::texte_commande(config, args)?),
            ".info" => match args {
                Some("session") => {
                    let info = config.read().session_info()?;
                    print!("{info}");
                }
                Some("rag") => {
                    let info = config.read().rag_info()?;
                    print!("{info}");
                }
                Some("agent") => {
                    let info = config.read().agent_info()?;
                    print!("{info}");
                }
                Some(_) => unknown_command()?,
                None => {
                    let output = config.read().sysinfo()?;
                    print!("{output}");
                }
            },
            ".models" => println!("{}", models_text(config)),
            ".model" => match args {
                Some(name) => {
                    config.write().set_model(name)?;
                }
                None => {
                    if config.read().macro_flag {
                        println!("Utilisation : .model <nom>");
                    } else {
                        config.write().select_model()?;
                    }
                }
            },
            ".undo" => println!("{}", crate::snapshot::texte_commande(args)),
            ".todo" => println!("{}", crate::todo::texte()),
            ".plan" => {
                let dossier = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                println!("{}", crate::citations::texte_commande_plan(args, &dossier));
            }
            ".diff" => println!("{}", crate::snapshot::diff_depot()),
            ".check" => println!("{}", crate::check::texte_commande(args)),
            ".memoire" => println!("{}", crate::memoire::texte_commande(args)),
            ".contexte" => println!("{}", crate::contexte::texte(config)?),
            ".auto" => { lancer_auto(config, abort_signal.clone(), args.unwrap_or(""), None).await?; },
            ".perm" => match args {
                None => println!("{}", config.read().perm_info()),
                Some(value) => {
                    config.write().set_perm_level(value.trim())?;
                    println!("{}", config.read().perm_info());
                }
            },
            ".session" => {
                config.write().use_session(args)?;
                Config::maybe_autoname_session(config.clone());
            }
            ".rag" => match args {
                Some(name) => {
                    Config::use_rag(config, Some(name), abort_signal.clone()).await?;
                }
                None => {
                    if config.read().macro_flag {
                        Config::use_rag(config, None, abort_signal.clone()).await?;
                    } else {
                        Config::select_rag(config, abort_signal.clone(), true).await?;
                    }
                }
            },
            ".rags" => match args {
                Some(name) => {
                    Config::use_rag(config, Some(name), abort_signal.clone()).await?;
                }
                None => {
                    if config.read().macro_flag {
                        println!("Usage: .rags [<nom>]");
                    } else {
                        Config::select_rag(config, abort_signal.clone(), false).await?;
                    }
                }
            },
            ".agent" => match split_first_arg(args) {
                Some(("new", spec)) => {
                    if config.read().macro_flag {
                        println!("Utilisation : .agent new (création interactive indisponible dans une macro)");
                    } else {
                        let chosen = config.read().create_agent(spec)?;
                        if let Some(name) = chosen {
                            Config::use_agent(config, &name, None, abort_signal.clone()).await?;
                        }
                    }
                }
                Some((agent_name, args)) => {
                    let (new_args, _) = split_args_text(args.unwrap_or_default(), cfg!(windows));
                    let (session_name, variable_pairs) = match new_args.first() {
                        Some(name) if name.contains('=') => (None, new_args.as_slice()),
                        Some(name) => (Some(name.as_str()), &new_args[1..]),
                        None => (None, &[] as &[String]),
                    };
                    let variables: AgentVariables = variable_pairs
                        .iter()
                        .filter_map(|v| v.split_once('='))
                        .map(|(key, value)| (key.to_string(), value.to_string()))
                        .collect();
                    if variables.len() != variable_pairs.len() {
                        bail!("Certaines valeurs de variables ne sont pas des paires clé=valeur");
                    }
                    if !variables.is_empty() {
                        config.write().agent_variables = Some(variables);
                    }
                    let ret =
                        Config::use_agent(config, agent_name, session_name, abort_signal.clone())
                            .await;
                    config.write().agent_variables = None;
                    ret?;
                }
                None => {
                    if config.read().macro_flag {
                        println!(r#"Utilisation : .agent <nom-agent> [nom-session] [clé=valeur]..."#)
                    } else {
                        let chosen = config.read().prompt_agent_choice()?;
                        if let Some(name) = chosen {
                            Config::use_agent(config, &name, None, abort_signal.clone()).await?;
                        }
                    }
                }
            },
            ".starter" => match args {
                Some(id) => {
                    let mut text = None;
                    if let Some(agent) = config.read().agent.as_ref() {
                        for (i, value) in agent.conversation_staters().iter().enumerate() {
                            if (i + 1).to_string() == id {
                                text = Some(value.clone());
                            }
                        }
                    }
                    match text {
                        Some(text) => {
                            println!("{}", dimmed_text(&format!(">> {text}")));
                            let input = Input::from_str(config, &text, None);
                            ask(config, abort_signal.clone(), input, true, true).await?;
                        }
                        None => {
                            bail!("Valeur d’amorce invalide");
                        }
                    }
                }
                None => {
                    let banner = config.read().agent_banner()?;
                    config.read().print_markdown(&banner)?;
                }
            },
            ".save" => match split_first_arg(args) {
                Some(("session", name)) => {
                    config.write().save_session(name)?;
                }
                _ => {
                    println!(r#"Utilisation : .save session [nom]"#)
                }
            },
            ".edit" => {
                if config.read().macro_flag {
                    bail!("Impossible d’effectuer cette opération depuis une macro")
                }
                match args {
                    Some("config") => {
                        config.read().edit_config()?;
                    }
                    Some("session") => {
                        config.write().edit_session()?;
                    }
                    Some("rag-docs") => {
                        Config::edit_rag_docs(config, abort_signal.clone()).await?;
                    }
                    Some("agent-config") => {
                        config.write().edit_agent_config()?;
                    }
                    _ => {
                        println!(r#"Utilisation : .edit <config|session|rag-docs|agent-config>"#)
                    }
                }
            }
            ".compress" => match args {
                Some("session") => {
                    abortable_run_with_spinner(
                        Config::compress_session(config),
                        "Compression",
                        abort_signal.clone(),
                    )
                    .await?;
                    println!("✓ Session compressée avec succès.");
                }
                _ => {
                    println!(r#"Utilisation : .compress session"#)
                }
            },
            ".empty" => match args {
                Some("session") => {
                    config.write().empty_session()?;
                }
                _ => {
                    println!(r#"Utilisation : .empty session"#)
                }
            },
            ".rebuild" => match args {
                Some("rag") => {
                    Config::rebuild_rag(config, abort_signal.clone()).await?;
                }
                _ => {
                    println!(r#"Utilisation : .rebuild rag"#)
                }
            },
            ".sources" => match args {
                Some("rag") => {
                    let output = Config::rag_sources(config)?;
                    println!("{output}");
                }
                _ => {
                    println!(r#"Utilisation : .sources rag"#)
                }
            },
            ".macro" => match split_first_arg(args) {
                Some((name, extra)) => {
                    if !Config::has_macro(name) && extra.is_none() {
                        config.write().new_macro(name)?;
                    } else {
                        macro_execute(config, name, extra, abort_signal.clone()).await?;
                    }
                }
                None => println!("Utilisation : .macro <nom> <texte>..."),
            },
            ".file" => match args {
                Some(args) => {
                    let (files, text) = split_args_text(args, cfg!(windows));
                    let input = Input::from_files_with_spinner(
                        config,
                        text,
                        files,
                        None,
                        abort_signal.clone(),
                    )
                    .await?;
                    ask(config, abort_signal.clone(), input, true, true).await?;
                }
                None => println!(
                    r#"Utilisation : .file <fichier|dossier|url|cmd|chargeur:ressource|%%>... [-- <texte>...]

.file /tmp/file.txt
.file src/ Cargo.toml -- analyze
.file https://example.com/file.txt -- résumer
.file https://example.com/image.png -- reconnaître le texte
.file `git diff` -- Générer un message de commit git
.file jina:https://example.com
.file %% -- traduire la dernière réponse en anglais"#
                ),
            },
            ".codefile" => match args {
                Some(description) if !description.trim().is_empty() => {
                    println!("{}", codefile_generate(config, description, abort_signal.clone()).await?);
                }
                _ => println!("Utilisation : .codefile <description du code à générer>"),
            },
            ".continue" => {
                let LastMessage {
                    mut input,
                    output,
                    resume_hint,
                    ..
                } = match config
                    .read()
                    .last_message
                    .as_ref()
                    .filter(|v| v.continuous && (!v.output.is_empty() || v.resume_hint.is_some()))
                    .cloned()
                {
                    Some(v) => v,
                    None => bail!("Impossible de poursuivre la réponse"),
                };
                if let Some(hint) = resume_hint {
                    input.set_resume_hint(hint);
                }
                input.set_continue_output(&output);
                ask(config, abort_signal.clone(), input, true, true).await?;
            }
            ".regenerate" => {
                let LastMessage { mut input, .. } = match config
                    .read()
                    .last_message
                    .as_ref()
                    .filter(|v| v.continuous)
                    .cloned()
                {
                    Some(v) => v,
                    None => bail!("Impossible de régénérer la réponse"),
                };
                input.set_regenerate();
                ask(config, abort_signal.clone(), input, true, true).await?;
            }
            ".set" => match args {
                Some(args) => {
                    Config::update(config, args)?;
                }
                _ => {
                    println!("Utilisation : .set <clé> <valeur>...")
                }
            },
            ".delete" => match args {
                Some(args) => {
                    Config::delete(config, args)?;
                }
                _ => {
                    println!("Utilisation : .delete <session|rag|macro|agent|agent-data>")
                }
            },
            ".copy" => {
                let output = match config
                    .read()
                    .last_message
                    .as_ref()
                    .filter(|v| !v.output.is_empty())
                    .map(|v| v.output.clone())
                {
                    Some(v) => v,
                    None => bail!("Aucune réponse de chat à copier"),
                };
                set_text(&output).context("Échec de la copie de la dernière réponse")?;
            }
            ".exit" => match args {
                Some("session") => {
                    if config.read().agent.is_some() {
                        config.write().exit_agent_session()?;
                    } else {
                        config.write().exit_session()?;
                    }
                }
                Some("rag") => {
                    config.write().exit_rag()?;
                }
                Some("agent") => {
                    config.write().exit_agent()?;
                }
                Some(_) => unknown_command()?,
                None => {
                    return Ok(true);
                }
            },
            ".clear" => match args {
                Some("messages") => {
                    bail!("Utilisez plutôt '.empty session'");
                }
                _ => unknown_command()?,
            },
            _ => unknown_command()?,
        },
        None => {
            let input = Input::from_str(config, line, None);
            ask(config, abort_signal.clone(), input, true, true).await?;
        }
    }

    if !config.read().macro_flag {
        println!();
    }

    Ok(false)
}

async fn ask(
    config: &GlobalConfig,
    abort_signal: AbortSignal,
    input: Input,
    with_embeddings: bool,
    print: bool,
) -> Result<Vec<String>> {
    ask_avec_progres(config, abort_signal, input, with_embeddings, print, None).await
}

/// Comme `ask`, mais envoie chaque ligne d’outil dès qu’elle est produite (interface TUI).
async fn ask_avec_progres(
    config: &GlobalConfig,
    abort_signal: AbortSignal,
    mut input: Input,
    with_embeddings: bool,
    print: bool,
    progres: Option<tokio::sync::mpsc::UnboundedSender<Progres>>,
) -> Result<Vec<String>> {
    if input.is_empty() {
        return Ok(vec![]);
    }
    if with_embeddings {
        input.use_embeddings(abort_signal.clone()).await?;
    }
    while config.read().is_compressing_session() {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    let _tour_guard = TourEnCoursGuard;
    crate::snapshot::nouveau_tour();
    let mut files = vec![];
    let mut patinage = SuiviPatinage::default();
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "?".into());
    for tour in 1..=TOURS_OUTILS_MAX {
        TOUR_EN_COURS.store(tour, std::sync::atomic::Ordering::Relaxed);
        emettre(
            &mut files,
            &progres,
            format!("⏳ Réflexion… (tour {tour}/{TOURS_OUTILS_MAX})"),
        );
        let client = input.create_client()?;
        config.write().before_chat_completion(&input)?;
        let en_direct = progres.is_some() && input.stream();
        let (output, mut tool_results) = match (&progres, en_direct) {
            (Some(tx), true) => {
                call_chat_completions_live(&input, client.as_ref(), abort_signal.clone(), tx.clone())
                    .await?
            }
            _ if print && input.stream() => {
                call_chat_completions_streaming(&input, client.as_ref(), abort_signal.clone()).await?
            }
            _ => call_chat_completions(&input, print, false, client.as_ref(), abort_signal.clone()).await?,
        };
        if !en_direct {
            if let Some(raisonnement) = crate::utils::extract_think_tag(&output) {
                emettre(&mut files, &progres, "🧠 Raisonnement".to_string());
                for ligne in raisonnement.lines() {
                    emettre(&mut files, &progres, format!("▏ {ligne}"));
                }
            }
        }
        config
            .write()
            .after_chat_completion(&input, &output, &tool_results)?;
        if tool_results.is_empty() {
            Config::maybe_autoname_session(config.clone());
            Config::maybe_compress_session(config.clone());
            return Ok(files);
        }
        for result in &mut tool_results {
            if let Some(alerte) = patinage.observer(result) {
                emettre(&mut files, &progres, alerte);
            }
            emettre(&mut files, &progres, ligne_outil_avec_contexte(result, tour, &cwd));
            // Commande refusée : pas de code de retour, donc pas de cadre de sortie vide.
            // En direct (TUI), la sortie a déjà été diffusée au fil de l’eau pendant cmd_run.
            if !en_direct && result.call.name == "cmd_run" && result.output.get("code").is_some() {
                for ligne in bloc_sortie_commande(&result.output) {
                    emettre(&mut files, &progres, ligne);
                }
            }
            if matches!(result.call.name.as_str(), "fs_write" | "fs_edit" | "fs_multi_edit") {
                if let Some(path) = result.output.get("path").and_then(|path| path.as_str()) {
                    let resume = crate::snapshot::resume_fichier(std::path::Path::new(path))
                        .map(|resume| format!(" ({resume})"))
                        .unwrap_or_default();
                    emettre(&mut files, &progres, format!("✓ Fichier modifié : {path}{resume}"));
                    for ligne in apercu_modification(&result.call.arguments) {
                        emettre(&mut files, &progres, ligne);
                    }
                    if let Some(verification) = result.output.get("verification").and_then(|v| v.as_str()) {
                        for ligne in verification.lines() {
                            emettre(&mut files, &progres, format!("  {ligne}"));
                        }
                    }
                }
            }
        }
        input = input.merge_tool_results(output, tool_results);
    }
    // Pause sans perdre le travail : la session garde l’historique et les fichiers déjà écrits.
    let dernier_outil = files.last().cloned().unwrap_or_else(|| "aucun".into());
    let resume = resume_hint(&input.raw(), &dernier_outil);
    if let Some(last) = config.write().last_message.as_mut() {
        // Conserver l’historique complet des appels d’outils jusqu’au 40e tour.
        last.input = input.clone();
        last.resume_hint = Some(resume.clone());
    }
    emettre(
        &mut files,
        &progres,
        format!("⏸ Pause après {TOURS_OUTILS_MAX} tours d’outils. Écrivez « continue » pour reprendre."),
    );
    emettre(&mut files, &progres, resume);
    Ok(files)
}

/// `.auto <objectif>` : enchaîne analyste → plan → code, chaque phase recevant la sortie précédente.
/// L'agent reste `code` à la fin. Échap ou Ctrl+C interrompt entre deux phases.
async fn lancer_auto(
    config: &GlobalConfig,
    abort_signal: AbortSignal,
    objectif: &str,
    progres: Option<tokio::sync::mpsc::UnboundedSender<Progres>>,
) -> Result<Vec<String>> {
    let objectif = objectif.trim();
    if objectif.is_empty() {
        return Ok(vec!["Utilisation : .auto <objectif>".into()]);
    }
    {
        let cfg = config.read();
        if !cfg.function_calling {
            bail!("Veuillez activer l’appel de fonctions avant d’utiliser .auto.");
        }
        if cfg.session.as_ref().is_some_and(|s| s.name() != crate::config::TEMP_SESSION_NAME) {
            bail!(".auto ne prend pas encore en charge les sessions nommées : risque d’écraser une session homonyme d’un autre agent.");
        }
    }
    let phases = [
        ("analyst", "Analyse"),
        ("plan", "Planification"),
        ("code", "Exécution"),
    ];
    let mut precedent = String::new();
    let mut trace = Vec::new();
    for (numero, (agent, titre)) in phases.iter().enumerate() {
        if abort_signal.aborted() {
            bail!("Interrompu.");
        }
        let entete = format!("── Phase {}/{} · {titre} ({agent}) ──", numero + 1, phases.len());
        if progres.is_none() { println!("{entete}"); }
        emettre(&mut trace, &progres, entete);
        if config.read().session.is_some() {
            let nouvel_agent = crate::config::Agent::init(config, agent, abort_signal.clone()).await?;
            config.write().changer_agent_en_gardant_session(nouvel_agent)?;
        } else {
            if config.read().agent.is_some() {
                config.write().exit_agent()?;
            }
            Config::use_agent(config, agent, None, abort_signal.clone()).await?;
        }
        let texte = if precedent.is_empty() {
            objectif.to_string()
        } else {
            format!("{precedent}\n\n# Objectif\n{objectif}")
        };
        let input = Input::from_str(config, &texte, None);
        let streaming = input.stream();
        ask_avec_progres(config, abort_signal.clone(), input, false, progres.is_none(), progres.clone()).await?;
        let sortie = {
            let cfg = config.read();
            let dernier = cfg.last_message.as_ref().context("Phase sans réponse du modèle")?;
            if dernier.resume_hint.is_some() {
                bail!("Phase {titre} inachevée après la limite de tours ; les phases suivantes ne seront pas lancées.");
            }
            if dernier.output.trim().is_empty() {
                bail!("Phase {titre} sans réponse ; les phases suivantes ne seront pas lancées.");
            }
            dernier.output.clone()
        };
        if progres.is_some() && !streaming {
            emettre(&mut trace, &progres, format!("aichat> {sortie}"));
        }
        if !precedent.is_empty() {
            precedent.push_str("\n\n");
        }
        precedent.push_str(&format!("# Sortie de la phase « {titre} » ({agent})\n{sortie}"));
    }
    Ok(trace)
}

fn emettre(
    files: &mut Vec<String>,
    progres: &Option<tokio::sync::mpsc::UnboundedSender<Progres>>,
    ligne: String,
) {
    if let Some(tx) = progres {
        let _ = tx.send(Progres::Ligne(ligne.clone()));
    }
    files.push(ligne);
}

/// Détecte la répétition à l’identique d’un même appel d’outil sur plusieurs tours (patinage).
#[derive(Default)]
struct SuiviPatinage {
    historique: Vec<(String, bool)>,
}

impl SuiviPatinage {
    fn observer(&mut self, result: &mut crate::function::ToolResult) -> Option<String> {
        let cle = format!("{}:{}", result.call.name, result.call.arguments);
        let echec = result.output.get("error").is_some()
            || result.output.get("code").and_then(|v| v.as_i64()).is_some_and(|c| c != 0);
        let total_memes = self.historique.iter().filter(|(k, _)| k == &cle).count() + 1;
        let echecs_memes = self
            .historique
            .iter()
            .filter(|(k, err)| k == &cle && *err)
            .count()
            + usize::from(echec);
        self.historique.push((cle, echec));

        if (echec && echecs_memes >= 2) || total_memes >= 3 {
            let conseil = format!(
                "Patinage détecté : l’appel « {} » a déjà été exécuté {total_memes} fois avec les mêmes arguments. Ne répète pas cet appel à l’identique : relis le contexte précis (fs_read avec debut/fin ou fs_grep), adapte ton approche ou explique le blocage à l’utilisateur.",
                result.call.name
            );
            if let Some(objet) = result.output.as_object_mut() {
                objet.insert("avertissement_harnais".to_string(), serde_json::Value::String(conseil));
            }
            return Some(format!(
                "⚠ Patinage détecté sur {} ({}× identique) — rappel injecté au modèle",
                result.call.name, total_memes
            ));
        }
        None
    }
}

/// Sortie d’une commande shell dans un encadré : code de retour, puis les dernières lignes.
fn bloc_sortie_commande(sortie: &serde_json::Value) -> Vec<String> {
    const LIGNES_MAX: usize = 12;
    let code = sortie.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
    let texte = sortie.get("sortie").and_then(|v| v.as_str()).unwrap_or_default();
    let lignes: Vec<&str> = texte.lines().collect();
    let mut bloc = vec![format!("┌ sortie · code {code}")];
    if lignes.len() > LIGNES_MAX {
        bloc.push(format!("│ … {} lignes masquées", lignes.len() - LIGNES_MAX));
    }
    for ligne in lignes.iter().rev().take(LIGNES_MAX).rev() {
        bloc.push(format!("│ {ligne}"));
    }
    bloc.push("└".to_string());
    bloc
}

/// Arguments d’un appel d’outil, reçus en objet ou en texte JSON selon le fournisseur.
fn arguments_outil(arguments: &serde_json::Value) -> serde_json::Value {
    match arguments {
        serde_json::Value::String(texte) => serde_json::from_str(texte).unwrap_or(serde_json::Value::Null),
        valeur => valeur.clone(),
    }
}

/// Aperçu d’un `fs_edit` ou `fs_multi_edit` : texte retiré puis texte ajouté, sans les lignes communes aux bords.
fn apercu_modification(arguments: &serde_json::Value) -> Vec<String> {
    let arguments = arguments_outil(arguments);
    if let Some(mods) = arguments.get("modifications").and_then(|v| v.as_array()) {
        let mut cumul = vec![];
        for item in mods.iter().take(4) {
            cumul.extend(apercu_unitaire(item));
        }
        return cumul;
    }
    apercu_unitaire(&arguments)
}

fn apercu_unitaire(arguments: &serde_json::Value) -> Vec<String> {
    const LIGNES_MAX: usize = 10;
    let lire = |cles: [&str; 3]| cles.iter().find_map(|cle| arguments.get(*cle)).and_then(|v| v.as_str());
    let (Some(avant), Some(apres)) = (lire(["old", "old_text", "search"]), lire(["new", "new_text", "replace"])) else {
        return vec![];
    };
    let (avant, apres): (Vec<&str>, Vec<&str>) = (avant.lines().collect(), apres.lines().collect());
    let debut = avant.iter().zip(&apres).take_while(|(a, b)| a == b).count();
    let fin = avant[debut..].iter().rev().zip(apres[debut..].iter().rev()).take_while(|(a, b)| a == b).count();
    let mut bloc = vec!["┌ diff".to_string()];
    for (signe, lignes) in [('-', &avant[debut..avant.len() - fin]), ('+', &apres[debut..apres.len() - fin])] {
        bloc.extend(lignes.iter().take(LIGNES_MAX).map(|ligne| format!("│ {signe}{ligne}")));
        if lignes.len() > LIGNES_MAX {
            bloc.push(format!("│ … {} lignes « {signe} » masquées (.diff pour tout voir)", lignes.len() - LIGNES_MAX));
        }
    }
    bloc.push("└".to_string());
    bloc
}

/// Résumé minimal injecté au modèle lors d’une reprise après la pause de 40 tours.
fn resume_hint(objectif: &str, dernier_outil: &str) -> String {
    let objectif: String = objectif.trim().chars().take(160).collect();
    let objectif = if objectif.is_empty() {
        "demande précédente".to_string()
    } else {
        objectif
    };
    format!(
        "Reprise après la pause de {TOURS_OUTILS_MAX} tours d’outils.\nObjectif : {objectif}\nDernier outil : {dernier_outil}\nProchain pas : reprendre depuis ce résultat, sans refaire les étapes déjà réussies ; corriger toute erreur citée puis relancer la vérification."
    )
}

fn ligne_outil_avec_contexte(result: &crate::function::ToolResult, tour: usize, cwd: &str) -> String {
    format!("[{tour}/{TOURS_OUTILS_MAX} · {cwd}] {}", ligne_outil(result))
}

/// Une ligne d’historique par appel d’outil : nom, cible, puis résultat ou erreur.
fn ligne_outil(result: &crate::function::ToolResult) -> String {
    let nom = result.call.name.as_str();
    let arguments = arguments_outil(&result.call.arguments);
    let cible = ["path", "commande", "motif", "symbole"]
        .iter()
        .find_map(|cle| arguments.get(*cle).and_then(|v| v.as_str()))
        .unwrap_or_default();
    let entete = if cible.is_empty() {
        format!("⚙ {nom}")
    } else {
        format!("⚙ {nom} {cible}")
    };
    if let Some(erreur) = result.output.get("error").and_then(|v| v.as_str()) {
        return format!("{entete} — ✗ {erreur}");
    }
    let sortie = &result.output;
    match nom {
        "cmd_run" => format!(
            "{entete} → code {}",
            sortie.get("code").and_then(|v| v.as_i64()).unwrap_or(-1)
        ),
        "fs_read" => {
            let caracteres = sortie
                .get("content")
                .and_then(|v| v.as_str())
                .map(|texte| texte.chars().count())
                .unwrap_or_default();
            format!("{entete} → {caracteres} caractères")
        }
        "fs_list" => {
            let entrees = sortie
                .get("entries")
                .and_then(|v| v.as_array())
                .map(|liste| liste.len())
                .unwrap_or_default();
            format!("{entete} → {entrees} entrées")
        }
        "fs_grep" => {
            let n = sortie
                .get("correspondances")
                .and_then(|v| v.as_u64())
                .or_else(|| sortie.get("resultats").and_then(|v| v.as_array()).map(|a| a.len() as u64))
                .unwrap_or_default();
            format!("{entete} → {n} résultat(s)")
        }
        "fs_glob" => {
            let n = sortie
                .get("fichiers")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or_default();
            format!("{entete} → {n} fichier(s)")
        }
        "code_symboles" => {
            let n = sortie
                .get("symboles")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or_default();
            format!("{entete} → {n} symbole(s)")
        }
        "code_usages" => {
            let defs = sortie
                .get("definitions")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or_default();
            let usages = sortie
                .get("usages")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or_default();
            format!("{entete} → {defs} déf., {usages} usage(s)")
        }
        "fs_multi_edit" => {
            let n = sortie
                .get("modifications_appliquees")
                .and_then(|v| v.as_u64())
                .unwrap_or_default();
            format!("{entete} → {n} modification(s)")
        }
        _ => format!("{entete} → ok"),
    }
}

/// Nombre maximal de tours d’outils par demande avant une pause propre.
const TOURS_OUTILS_MAX: usize = 40;

/// Tour d’outils en cours (0 hors demande), affiché dans la barre d’état du TUI.
static TOUR_EN_COURS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Remet le tour en cours à zéro à la fin de la demande, même en cas d’erreur.
struct TourEnCoursGuard;

impl Drop for TourEnCoursGuard {
    fn drop(&mut self) {
        TOUR_EN_COURS.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

fn tools_help(config: &GlobalConfig) -> String {
    let cfg = config.read();
    let Some(tools) = cfg.select_functions(&cfg.extract_role()) else {
        return "Aucun outil configuré pour le rôle ou l’agent actif.".into();
    };
    let mut list = format!("Outils configurés (.perm {}) :", cfg.perm_level());
    for tool in tools {
        list.push_str(&format!("\n- {} : {}", tool.name, tool.description));
    }
    list
}

fn parse_codefile_responses(text: &str) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = vec![];
    let mut current_path: Option<String> = None;
    let mut in_code = false;
    let mut code_lines: Vec<&str> = vec![];

    let flush = |entries: &mut Vec<(String, String)>,
                 current_path: &mut Option<String>,
                 code_lines: &mut Vec<&str>| {
        if let (Some(path), lines) = (current_path.take(), std::mem::take(code_lines)) {
            let code = lines.join("\n").trim().to_string();
            if !path.is_empty() && !code.is_empty() {
                entries.push((path, format!("{code}\n")));
            }
        }
    };

    for line in text.lines() {
        let trimmed = line.trim();
        if !in_code {
            if let Some(path) = trimmed.strip_prefix("FILE:") {
                flush(&mut entries, &mut current_path, &mut code_lines);
                let path = path
                    .trim()
                    .trim_matches(|c| c == '`' || c == '"' || c == '\'')
                    .trim()
                    .to_string();
                if !path.is_empty() {
                    current_path = Some(path);
                }
            } else if trimmed.starts_with("```") && current_path.is_some() {
                in_code = true;
            }
        } else if trimmed.starts_with("```") {
            in_code = false;
            flush(&mut entries, &mut current_path, &mut code_lines);
        } else {
            code_lines.push(line);
        }
    }
    flush(&mut entries, &mut current_path, &mut code_lines);
    entries
}

async fn codefile_generate(config: &GlobalConfig, description: &str, abort_signal: AbortSignal) -> Result<String> {
    let mut role = Role::new("%codefile%", CODEFILE_PROMPT);
    role.set_model(config.read().current_model().clone());
    let input = Input::from_str(config, description, Some(role));
    let client = input.create_client()?;
    let response = abortable_run_with_spinner(client.chat_completions(input), "Génération des fichiers", abort_signal).await?;
    let text = crate::utils::strip_think_tag(&response.text);
    let reasoning = response.text[..response.text.len() - text.len()].trim();
    let mut report = vec![];
    if !reasoning.is_empty() {
        report.push(reasoning.to_string());
    }
    let entries = parse_codefile_responses(&text);
    if entries.is_empty() {
        bail!(
            "Réponse inexploitable : aucun « FILE: <chemin> » suivi d’un bloc de code dans la réponse du modèle"
        );
    }
    // Contrôle .perm sur tous les fichiers avant toute écriture.
    for (path, _) in &entries {
        config.read().perm_guard_write(std::path::Path::new(path))?;
    }
    for (path, code) in &entries {
        let path_buf = std::path::PathBuf::from(path);
        if let Some(parent) = path_buf.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(&path_buf, code)
            .map_err(|err| anyhow!("Impossible d’écrire le fichier '{path}' : {err}"))?;
        report.push(format!("✓ Fichier écrit : {path} ({} octets)", code.len()));
    }
    if entries.len() > 1 {
        report.push(format!("✓ {} fichiers écrits.", entries.len()));
    }
    Ok(report.join("\n"))
}

/// Liste des modèles de chat (● = modèle actif), pour `.models`.
fn models_text(config: &GlobalConfig) -> String {
    let cfg = config.read();
    let actif = cfg.current_model().id();
    let modeles = crate::client::list_models(&cfg, crate::client::ModelType::Chat);
    if modeles.is_empty() {
        return "Aucun modèle configuré.".to_string();
    }
    modeles
        .iter()
        .map(|modele| {
            let id = modele.id();
            let marque = if id == actif { "●" } else { " " };
            format!("{marque} {id}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn unknown_command() -> Result<()> {
    bail!(r#"Commande inconnue. Tapez ".help" pour plus d’aide."#);
}

fn available_command_names(config: &GlobalConfig) -> Vec<&'static str> {
    let state = config.read().state();
    REPL_COMMANDS
        .iter()
        .filter(|cmd| cmd.is_valid(state))
        .map(|cmd| cmd.name)
        .collect()
}

fn dump_repl_help_text(config: &GlobalConfig) -> String {
    let mut context: Vec<String> = vec![];
    let cfg = config.read();
    if let Some(agent) = &cfg.agent {
        context.push(format!("agent {}", agent.name()));
    }
    if cfg.session.is_some() {
        context.push("session ouverte".to_string());
    }
    if let Some(rag) = &cfg.rag {
        context.push(format!("RAG {}", rag.name()));
    }
    context.push(format!("niveau .perm {}", cfg.perm_level()));
    drop(cfg);
    let available = available_command_names(config);
    let head = REPL_COMMANDS
        .iter()
        .map(|cmd| format!("{:<24} {}", cmd.name, cmd.description))
        .collect::<Vec<String>>()
        .join("\n");
    format!(
        "État actuel : {}\nCommandes disponibles maintenant : {}\n\n{head}\n\nTapez ::: pour démarrer l’édition multi-lignes, tapez ::: pour la terminer.\nAppuyez sur Ctrl+C pour annuler la réponse, Ctrl+D pour quitter le REPL.",
        context.join(", "),
        available.join(", "),
    )
}

fn dump_repl_help(config: &GlobalConfig) {
    println!("{}", dump_repl_help_text(config));
}

fn parse_command(line: &str) -> Option<(&str, Option<&str>)> {
    match COMMAND_RE.captures(line) {
        Ok(Some(captures)) => {
            let cmd = captures.get(1)?.as_str();
            let args = line[captures[0].len()..].trim();
            let args = if args.is_empty() { None } else { Some(args) };
            Some((cmd, args))
        }
        _ => None,
    }
}

fn split_first_arg(args: Option<&str>) -> Option<(&str, Option<&str>)> {
    args.map(|v| match v.split_once(' ') {
        Some((subcmd, args)) => (subcmd, Some(args.trim())),
        None => (v, None),
    })
}

pub fn split_args_text(line: &str, is_win: bool) -> (Vec<String>, &str) {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut unbalance: Option<char> = None;
    let mut prev_char: Option<char> = None;
    let mut text_starts_at = None;
    let unquote_word = |word: &str| {
        if ((word.starts_with('"') && word.ends_with('"'))
            || (word.starts_with('\'') && word.ends_with('\'')))
            && word.len() >= 2
        {
            word[1..word.len() - 1].to_string()
        } else {
            word.to_string()
        }
    };
    let chars: Vec<char> = line.chars().collect();

    for (i, char) in chars.iter().cloned().enumerate() {
        match unbalance {
            Some(ub_char) if ub_char == char => {
                word.push(char);
                unbalance = None;
            }
            Some(_) => {
                word.push(char);
            }
            None => match char {
                ' ' | '\t' | '\r' | '\n' => {
                    if char == '\r' && chars.get(i + 1) == Some(&'\n') {
                        continue;
                    }
                    if let Some('\\') = prev_char.filter(|_| !is_win) {
                        word.push(char);
                    } else if !word.is_empty() {
                        if word == "--" {
                            word.clear();
                            text_starts_at = Some(i + 1);
                            break;
                        }
                        words.push(unquote_word(&word));
                        word.clear();
                    }
                }
                '\'' | '"' | '`' => {
                    word.push(char);
                    unbalance = Some(char);
                }
                '\\' => {
                    if is_win || prev_char.map(|c| c == '\\').unwrap_or_default() {
                        word.push(char);
                    }
                }
                _ => {
                    word.push(char);
                }
            },
        }
        prev_char = Some(char);
    }

    if !word.is_empty() && word != "--" {
        words.push(unquote_word(&word));
    }
    let text = match text_starts_at {
        Some(start) => &line[start..],
        None => "",
    };

    (words, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_process_command_line() {
        assert_eq!(parse_command(" ."), Some((".", None)));
        assert_eq!(parse_command(" .model"), Some((".model", None)));
        assert_eq!(parse_command(" .model  "), Some((".model", None)));
        assert_eq!(
            parse_command(" .set dry_run true"),
            Some((".set", Some("dry_run true")))
        );
        assert_eq!(
            parse_command(" .set dry_run true  "),
            Some((".set", Some("dry_run true")))
        );
        assert_eq!(
            parse_command(".prompt \nabc\n"),
            Some((".prompt", Some("abc")))
        );
    }

     #[test]
    fn test_parse_codefile_responses() {
        let text = "FILE: src/main.rs\n```rust\nfn main() {}\n```";
        assert_eq!(
            parse_codefile_responses(text),
            vec![("src/main.rs".to_string(), "fn main() {}\n".to_string())]
        );
        let multi = "FILE: Cargo.toml\n```toml\n[package]\nname = \"calc\"\n```\nFILE: src/main.rs\n```rust\nfn main() {}\n```";
        assert_eq!(
            parse_codefile_responses(multi),
            vec![
                (
                    "Cargo.toml".to_string(),
                    "[package]\nname = \"calc\"\n".to_string()
                ),
                ("src/main.rs".to_string(), "fn main() {}\n".to_string()),
            ]
        );
        assert!(parse_codefile_responses("pas de fichier ici").is_empty());
        assert!(parse_codefile_responses("FILE: a.rs\nsans bloc de code").is_empty());
    }

    #[test]
    fn test_split_args_text() {
        assert_eq!(split_args_text("", false), (vec![], ""));
        assert_eq!(
            split_args_text("file.txt", false),
            (vec!["file.txt".into()], "")
        );
        assert_eq!(
            split_args_text("file.txt --", false),
            (vec!["file.txt".into()], "")
        );
        assert_eq!(
            split_args_text("file.txt -- hello", false),
            (vec!["file.txt".into()], "hello")
        );
        assert_eq!(
            split_args_text("file.txt -- \thello", false),
            (vec!["file.txt".into()], "\thello")
        );
        assert_eq!(
            split_args_text("file.txt --\nhello", false),
            (vec!["file.txt".into()], "hello")
        );
        assert_eq!(
            split_args_text("file.txt --\r\nhello", false),
            (vec!["file.txt".into()], "hello")
        );
        assert_eq!(
            split_args_text("file.txt --\rhello", false),
            (vec!["file.txt".into()], "hello")
        );
        assert_eq!(
            split_args_text(r#"file1.txt 'file2.txt' "file3.txt""#, false),
            (
                vec!["file1.txt".into(), "file2.txt".into(), "file3.txt".into()],
                ""
            )
        );
        assert_eq!(
            split_args_text(r#"./file1.txt 'file1 - Copy.txt' file\ 2.txt"#, false),
            (
                vec![
                    "./file1.txt".into(),
                    "file1 - Copy.txt".into(),
                    "file 2.txt".into()
                ],
                ""
            )
        );
        assert_eq!(
            split_args_text(r#".\file.txt C:\dir\file.txt"#, true),
            (vec![".\\file.txt".into(), "C:\\dir\\file.txt".into()], "")
        );
    }
}

#[cfg(test)]
mod tests_outils {
    use super::*;
    use crate::function::{ToolCall, ToolResult};
    use serde_json::json;

    #[test]
    fn tool_lines_show_target_and_outcome() {
        let lecture = ToolResult::new(
            ToolCall::new("fs_read".into(), json!({"path": "AGENTS.md"}), None),
            json!({"path": "AGENTS.md", "content": "abc"}),
        );
        assert_eq!(ligne_outil(&lecture), "⚙ fs_read AGENTS.md → 3 caractères");

        let erreur = ToolResult::new(
            ToolCall::new("fs_read".into(), json!("{\"path\":\"absent.md\"}"), None),
            json!({"error": "Impossible de lire le fichier 'absent.md'"}),
        );
        assert!(ligne_outil(&erreur).starts_with("⚙ fs_read absent.md — ✗ Impossible"));

        let commande = ToolResult::new(
            ToolCall::new("cmd_run".into(), json!({"commande": "ls"}), None),
            json!({"code": 0, "sortie": "AGENTS.md\n"}),
        );
        assert_eq!(ligne_outil(&commande), "⚙ cmd_run ls → code 0");
    }

    #[test]
    fn tool_line_with_context_shows_turn_and_cwd() {
        let lecture = ToolResult::new(
            ToolCall::new("fs_read".into(), json!({"path": "AGENTS.md"}), None),
            json!({"path": "AGENTS.md", "content": "abc"}),
        );
        assert_eq!(
            ligne_outil_avec_contexte(&lecture, 3, "/tmp/projet"),
            "[3/40 · /tmp/projet] ⚙ fs_read AGENTS.md → 3 caractères"
        );
    }

    #[test]
    fn resume_hint_includes_goal_last_tool_and_next_step() {
        let hint = resume_hint("Corriger le test qui échoue", "⚙ cmd_run cargo test — ✗ erreur");
        assert!(hint.contains("Objectif : Corriger le test qui échoue"));
        assert!(hint.contains("Dernier outil : ⚙ cmd_run cargo test — ✗ erreur"));
        assert!(hint.contains("sans refaire les étapes déjà réussies"));
    }

    #[test]
    fn suivi_patinage_injecte_un_rappel_apres_deux_echecs_ou_trois_appels_identiques() {
        let mut suivi = SuiviPatinage::default();
        let mut echec1 = ToolResult::new(
            ToolCall::new("fs_edit".into(), json!({"path": "a.rs", "old": "x", "new": "y"}), None),
            json!({"error": "introuvable"}),
        );
        assert!(suivi.observer(&mut echec1).is_none());

        let mut echec2 = echec1.clone();
        let alerte = suivi.observer(&mut echec2);
        assert!(alerte.is_some());
        assert!(echec2.output["avertissement_harnais"]
            .as_str()
            .unwrap()
            .contains("Patinage détecté"));

        let mut lecture = ToolResult::new(
            ToolCall::new("fs_read".into(), json!({"path": "b.rs"}), None),
            json!({"path": "b.rs", "content": "ok"}),
        );
        assert!(suivi.observer(&mut lecture.clone()).is_none());
        assert!(suivi.observer(&mut lecture.clone()).is_none());
        assert!(suivi.observer(&mut lecture).is_some());
    }
}

#[cfg(test)]
mod tests_apercu {
    use super::apercu_modification;
    use serde_json::json;

    #[test]
    fn apercu_sans_les_lignes_communes() {
        let bloc = apercu_modification(&json!({"old": "a\nb\nc", "new": "a\nB\nB2\nc"}));
        assert_eq!(bloc, vec!["┌ diff", "│ -b", "│ +B", "│ +B2", "└"]);
        // Arguments transmis en texte JSON, et fs_write (sans ancien texte).
        let texte = json!("{\"old\": \"x\", \"new\": \"y\"}");
        assert_eq!(apercu_modification(&texte), vec!["┌ diff", "│ -x", "│ +y", "└"]);
        assert!(apercu_modification(&json!({"path": "a", "content": "b"})).is_empty());
    }
}

#[cfg(test)]
mod tests_bout_en_bout {
    use super::*;
    use crate::config::Agent;
    use crate::utils::create_abort_signal;
    use bytes::Bytes;
    use http::Response;
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use parking_lot::{Mutex, RwLock};
    use serde_json::{json, Value};
    use std::convert::Infallible;
    use std::sync::Arc;
    use tokio::net::TcpListener;

    /// Lance le scénario dans un processus isolé : aucune variable d'API ni
    /// configuration utilisateur ne peut influencer la destination du modèle.
    #[test]
    fn auto_avec_modele_factice_en_processus_isole() {
        let dossier = std::env::temp_dir().join(format!("aichat-auto-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dossier).unwrap();
        let executable = std::env::current_exe().unwrap();
        let mut enfant = std::process::Command::new(executable)
            .args(["--exact", "repl::tests_bout_en_bout::scenario_auto_isole", "--ignored", "--nocapture"])
            .env_clear()
            .env("HOME", &dossier)
            .env("AICHAT_CONFIG_DIR", dossier.join("configuration"))
            .env("AICHAT_SCENARIO_TEST_ISOLE", &dossier)
            .env("RUST_TEST_THREADS", "1")
            .current_dir(&dossier)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let debut = std::time::Instant::now();
        let depasse = loop {
            if enfant.try_wait().unwrap().is_some() { break false; }
            if debut.elapsed() > std::time::Duration::from_secs(45) {
                let _ = enfant.kill();
                break true;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        };
        let resultat = enfant.wait_with_output().unwrap();
        let code = resultat.status;
        let stdout = String::from_utf8_lossy(&resultat.stdout);
        let stderr = String::from_utf8_lossy(&resultat.stderr);
        let _ = std::fs::remove_dir_all(&dossier);
        assert!(!depasse, "scénario .auto interrompu après 45 secondes");
        assert!(code.success(), "scénario .auto échoué :\n{stdout}\n{stderr}");
        assert!(stdout.contains("1 passed"), "le scénario enfant n'a pas été exécuté : {stdout}");
    }

    #[tokio::test]
    #[ignore = "exécuté par auto_avec_modele_factice_en_processus_isole"]
    async fn scenario_auto_isole() {
        let dossier = std::env::current_dir().unwrap();
        assert_eq!(std::env::var_os("AICHAT_SCENARIO_TEST_ISOLE").as_deref(), Some(dossier.as_os_str()),
            "Ce scénario doit être lancé par son test parent isolé.");
        assert_eq!(std::env::var_os("AICHAT_CONFIG_DIR").as_deref(),
            Some(dossier.join("configuration").as_os_str()), "Configuration de test non isolée.");
        use std::io::Write;
        std::fs::OpenOptions::new().write(true).create_new(true).open(dossier.join("exemple.rs"))
            .unwrap().write_all(b"fn exemple() {}\n").unwrap();
        let modele = crate::test_support::FauxModele::demarrer(vec![
            crate::test_support::reponse_texte("Analyse : exemple.rs:1 existe."),
            crate::test_support::reponse_texte("1. [Fichiers] exemple.rs:1 [Action] examiner [Vérification] test\n2. [Fichiers] exemple.rs:1 [Action] vérifier [Vérification] test"),
            crate::test_support::reponse_texte("Travail terminé sans écriture."),
        ]).await;
        let yaml = format!(
            "model: faux:codeur\nstream: false\nfunction_calling: true\nperm_level: r--\nsave: false\nsave_session: false\nclients:\n  - type: openai-compatible\n    name: faux\n    api_base: http://127.0.0.1:{}/v1\n    models:\n      - name: codeur\n        supports_function_calling: true\n        max_input_tokens: 32000\n",
            modele.port
        );
        let mut cfg: Config = serde_yaml::from_str(&yaml).unwrap();
        cfg.setup_model().unwrap();
        cfg.creer_session_temporaire_pour_test();
        let parent = Agent::integre_pour_test(&cfg, "code").unwrap();
        cfg.agent = Some(parent);
        let config: GlobalConfig = Arc::new(RwLock::new(cfg));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        lancer_auto(&config, create_abort_signal(), "Examiner exemple.rs", Some(tx)).await.unwrap();

        assert_eq!(config.read().agent.as_ref().unwrap().name(), "code");
        assert!(config.read().session.is_some());
        let requetes = modele.requetes.lock();
        assert_eq!(requetes.len(), 3);
        let phase1 = requetes[0].to_string();
        let phase2 = requetes[1].to_string();
        let phase3 = requetes[2].to_string();
        assert!(phase1.contains("Examiner exemple.rs"));
        assert!(phase2.contains("Analyse : exemple.rs:1 existe."));
        assert!(phase3.contains("Analyse : exemple.rs:1 existe."));
        assert!(phase3.contains("[Action] examiner"));
        assert!(!crate::todo::taches().is_empty(), "le plan doit alimenter .todo");
        let mut lignes = Vec::new();
        while let Ok(Progres::Ligne(ligne)) = rx.try_recv() { lignes.push(ligne); }
        assert!(lignes.iter().any(|l| l.contains("Phase 1/3")));
        assert!(lignes.iter().any(|l| l.contains("Phase 2/3")));
        assert!(lignes.iter().any(|l| l.contains("Phase 3/3")));
        drop(requetes);

        // Chaque phase est suspendue pendant son appel au faux modèle avant
        // l'interruption : aucune requête de la phase suivante ne doit partir.
        for phase in 1..=3 {
            let mut reponses = Vec::new();
            for _ in 1..phase {
                reponses.push(crate::test_support::reponse_texte("Rapport synthétique exemple.rs:1"));
            }
            reponses.push(json!({"__attente": true}));
            let modele = crate::test_support::FauxModele::demarrer(reponses).await;
            let yaml = format!(
                "model: faux:codeur\nstream: false\nfunction_calling: true\nperm_level: r--\nsave: false\nsave_session: false\nclients:\n  - type: openai-compatible\n    name: faux\n    api_base: http://127.0.0.1:{}/v1\n    models:\n      - name: codeur\n        supports_function_calling: true\n        max_input_tokens: 32000\n",
                modele.port
            );
            let mut cfg: Config = serde_yaml::from_str(&yaml).unwrap();
            cfg.setup_model().unwrap();
            cfg.creer_session_temporaire_pour_test();
            cfg.agent = Some(Agent::integre_pour_test(&cfg, "code").unwrap());
            let config: GlobalConfig = Arc::new(RwLock::new(cfg));
            let interruption = create_abort_signal();
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let appel = lancer_auto(&config, interruption.clone(), "Tester l'interruption", Some(tx));
            tokio::pin!(appel);
            tokio::select! {
                notification = tokio::time::timeout(std::time::Duration::from_secs(10), modele.requete_bloquee.notified()) => {
                    notification.expect("le faux modèle n'a pas reçu la requête attendue");
                }
                resultat = &mut appel => panic!("arrêt inattendu avant l'interruption : {resultat:?}"),
            }
            interruption.set_ctrlc();
            let resultat = tokio::time::timeout(std::time::Duration::from_secs(10), &mut appel)
                .await.expect("l'interruption ne s'est pas propagée");
            assert!(resultat.is_err(), "phase {phase} : l'interruption doit arrêter .auto");
            assert_eq!(modele.requetes.lock().len(), phase, "une phase supplémentaire a été lancée");
        }

        // Appel natif complet du sous-agent, y compris son initialisation réelle.
        // Le faux modèle forge volontairement un appel d'écriture interdit.
        let modele = crate::test_support::FauxModele::demarrer(vec![
            crate::test_support::reponse_outils(vec![
                ("lecture", "fs_read", json!({"path": "exemple.rs"})),
                ("ecriture", "fs_write", json!({"path": "interdit.txt", "content": "interdit"})),
            ]),
            crate::test_support::reponse_texte("La fonction est dans exemple.rs:1."),
        ]).await;
        let yaml = format!(
            "model: faux:codeur\nstream: false\nfunction_calling: true\nperm_level: r--\nsave: false\nsave_session: false\nclients:\n  - type: openai-compatible\n    name: faux\n    api_base: http://127.0.0.1:{}/v1\n    models:\n      - name: codeur\n        supports_function_calling: true\n        max_input_tokens: 32000\n",
            modele.port
        );
        let mut cfg: Config = serde_yaml::from_str(&yaml).unwrap();
        cfg.setup_model().unwrap();
        cfg.creer_session_temporaire_pour_test();
        cfg.agent = Some(Agent::integre_pour_test(&cfg, "code").unwrap());
        let config: GlobalConfig = Arc::new(RwLock::new(cfg));
        let avant = format!("{:?}", config.read().session);
        let appel = crate::function::ToolCall::new(
            "sous_agent".into(), json!({"agent":"analyst", "mission":"Localise exemple"}), None,
        );
        let resultats = crate::function::eval_tool_calls_async(
            &config, vec![appel], create_abort_signal()
        ).await.unwrap();
        assert_eq!(resultats[0].output["synthese"], "La fonction est dans exemple.rs:1.");
        assert!(!dossier.join("interdit.txt").exists());
        assert_eq!(avant, format!("{:?}", config.read().session));
        let requetes = modele.requetes.lock();
        assert_eq!(requetes.len(), 2);
        assert!(requetes[1].to_string().contains("Outil interdit au sous-agent"));
        assert!(requetes[1].to_string().contains("fn exemple()"));
    }

    /// Construit un flux SSE OpenAI contenant soit des appels d’outils, soit une réponse texte.
    fn flux_sse_appels(appels: &[(&str, &str, Value)]) -> String {
        let mut sse = String::new();
        for (index, (id, nom, args)) in appels.iter().enumerate() {
            let chunk = json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": index,
                            "id": id,
                            "type": "function",
                            "function": {
                                "name": nom,
                                "arguments": args.to_string(),
                            }
                        }]
                    }
                }]
            });
            sse.push_str(&format!("data: {chunk}\n\n"));
        }
        sse.push_str("data: [DONE]\n\n");
        sse
    }

    fn flux_sse_texte(morceaux: &[&str]) -> String {
        let mut sse = String::new();
        for morceau in morceaux {
            let chunk = json!({"choices": [{"delta": {"content": morceau}}]});
            sse.push_str(&format!("data: {chunk}\n\n"));
        }
        sse.push_str("data: [DONE]\n\n");
        sse
    }

    #[tokio::test]
    async fn parcours_analyste_puis_relais_build_et_cmd_run_en_direct() {
        let dossier = std::env::current_dir().unwrap();
        crate::citations::effacer_rapport_test(&dossier);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requetes: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![]));
        let requetes_srv = requetes.clone();

        let serveur = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let requetes_conn = requetes_srv.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: http::Request<Incoming>| {
                        let requetes_req = requetes_conn.clone();
                        async move {
                            let octets = req.into_body().collect().await.unwrap().to_bytes();
                            let corps: Value = serde_json::from_slice(&octets).unwrap();
                            let numero = {
                                let mut garde = requetes_req.lock();
                                garde.push(corps);
                                garde.len()
                            };
                            let sse = match numero {
                                1 => flux_sse_appels(&[
                                    ("call_1", "fs_grep", json!({"motif": "aichat-code", "path": "Cargo.toml"})),
                                    ("call_2", "fs_read", json!({"path": "Cargo.toml", "debut": 1, "fin": 4})),
                                    ("call_3", "git_lire", json!({"action": "status"})),
                                ]),
                                2 => flux_sse_texte(&[
                                    "<think>Vérification terminée</think>",
                                    "Nom du paquet dans Cargo.toml:2 ; référence erronée Cargo.toml:9999.",
                                ]),
                                3 => flux_sse_appels(&[(
                                    "call_4",
                                    "cmd_run",
                                    json!({"commande": "printf 'etape_un\\netape_deux\\n'"}),
                                )]),
                                _ => flux_sse_texte(&["Exécution vérifiée."]),
                            };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(200)
                                    .header("content-type", "text/event-stream")
                                    .body(Full::new(Bytes::from(sse)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let yaml_cfg = format!(
            "model: faux:codeur\nstream: true\nfunction_calling: true\nperm_level: rwx-\nsave: false\nsave_session: false\nclients:\n  - type: openai-compatible\n    name: faux\n    api_base: http://127.0.0.1:{port}/v1\n    models:\n      - name: codeur\n        supports_function_calling: true\n        max_input_tokens: 32000\n"
        );
        let mut cfg: Config = serde_yaml::from_str(&yaml_cfg).unwrap();
        cfg.setup_model().unwrap();
        let analyst = Agent::integre_pour_test(&cfg, "analyst").unwrap();
        cfg.activer_agent_et_session_en_memoire(analyst).unwrap();
        let config: GlobalConfig = Arc::new(RwLock::new(cfg));

        // 1. Tour analyst : outils de lecture seule, AGENTS.md, citations vérifiées et mémorisées.
        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        let entree1 = Input::from_str(&config, "Où est défini Verdict ?", None);
        ask_avec_progres(&config, create_abort_signal(), entree1, false, false, Some(tx1))
            .await
            .unwrap();
        let mut trace1 = vec![];
        while let Ok(evt) = rx1.try_recv() {
            if let Progres::Ligne(l) = evt {
                trace1.push(l);
            }
        }
        assert!(trace1.iter().any(|l| l.contains("🧠 Raisonnement")), "{trace1:?}");
        assert!(trace1.iter().any(|l| l.contains("⚙ fs_grep")), "{trace1:?}");
        assert!(trace1.iter().any(|l| l.contains("⚙ fs_read")), "{trace1:?}");
        assert!(trace1.iter().any(|l| l.contains("⚙ git_lire")), "{trace1:?}");

        let reponse_analyst = config.read().last_message.as_ref().unwrap().output.clone();
        let bilan_citations = crate::citations::rapport(&reponse_analyst, &dossier);
        assert_eq!(bilan_citations[0], "1 référence(s) sur 2 à vérifier :");
        assert!(bilan_citations[1].contains("✗ Cargo.toml:9999"));
        assert!(crate::citations::a_rapport_pour(&dossier));

        // 2. Relais Tab vers plan puis code (build) en conservant la conversation.
        let plan = Agent::integre_pour_test(&config.read(), "plan").unwrap();
        config.write().changer_agent_en_gardant_session(plan).unwrap();
        let code = Agent::integre_pour_test(&config.read(), "code").unwrap();
        config.write().changer_agent_en_gardant_session(code).unwrap();

        // 3. Tour build (code) : cmd_run autorisé diffuse ses lignes en direct sans doublon.
        let cmd = "printf 'etape_un\\netape_deux\\n'";
        crate::function::autoriser_commande_pour_test(cmd);
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        let entree2 = Input::from_str(&config, "Lance la vérification", None);
        ask_avec_progres(&config, create_abort_signal(), entree2, false, false, Some(tx2))
            .await
            .unwrap();
        let mut trace2 = vec![];
        while let Ok(evt) = rx2.try_recv() {
            if let Progres::Ligne(l) = evt {
                trace2.push(l);
            }
        }
        assert_eq!(
            trace2.iter().filter(|l| l.as_str() == "│ etape_un").count(),
            1,
            "la ligne de cmd_run doit être diffusée en direct une seule fois : {trace2:?}"
        );
        assert!(trace2.iter().any(|l| l == "│ etape_deux"), "{trace2:?}");
        assert!(trace2.iter().any(|l| l == "└ code 0"), "{trace2:?}");
        assert!(trace2.iter().any(|l| l == "aichat> Exécution vérifiée."), "{trace2:?}");

        // 4. Vérification des requêtes reçues par le faux modèle (outils, consignes, historique, relais).
        {
            let vues = requetes.lock();
            assert_eq!(vues.len(), 4);

            // Requête 1 (analyst) : AGENTS.md injecté, outils lecture seule avec fs_grep et git_lire.
            let sys_analyst = vues[0]["messages"][0]["content"].as_str().unwrap();
            assert!(sys_analyst.contains("Tu es un analyste"));
            assert!(sys_analyst.contains("Consignes du projet (AGENTS.md"));
            let outils_analyst: Vec<&str> = vues[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["function"]["name"].as_str())
                .collect();
            assert!(outils_analyst.contains(&"fs_read"));
            assert!(outils_analyst.contains(&"fs_list"));
            assert!(outils_analyst.contains(&"fs_grep"));
            assert!(outils_analyst.contains(&"fs_glob"));
            assert!(outils_analyst.contains(&"code_symboles"));
            assert!(outils_analyst.contains(&"git_lire"));
            assert!(!outils_analyst.contains(&"cmd_run"));
            assert!(!outils_analyst.contains(&"fs_edit"));
            assert!(!outils_analyst.contains(&"fs_multi_edit"));

            // Requête 2 (retour des 3 outils à analyst) : résultats réels présents.
            let messages_r2 = serde_json::to_string(&vues[1]["messages"]).unwrap();
            assert!(messages_r2.contains("Cargo.toml:2:"));
            assert!(messages_r2.contains("1: [package]") && messages_r2.contains("2: name ="), "{messages_r2}");

            // Requête 3 (build après Tab) : historique conservé + rapport vérifié de l’analyste dans system.
            let sys_code = vues[2]["messages"][0]["content"].as_str().unwrap();
            assert!(sys_code.contains("Tu es un agent de développement"));
            assert!(sys_code.contains("# Rapport vérifié de l’analyste"), "{sys_code}");
            assert!(sys_code.contains("Références vérifiées (✓) : Cargo.toml:2"), "{sys_code}");
            assert!(sys_code.contains("✗ Cargo.toml:9999"), "{sys_code}");
            let messages_r3 = serde_json::to_string(&vues[2]["messages"]).unwrap();
            assert!(messages_r3.contains("Où est défini Verdict ?"), "historique du tour 1 perdu");
            let outils_code: Vec<&str> = vues[2]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["function"]["name"].as_str())
                .collect();
            assert!(outils_code.contains(&"cmd_run"));
            assert!(outils_code.contains(&"fs_edit"));
            assert!(outils_code.contains(&"fs_multi_edit"));
        }

        serveur.abort();
        crate::citations::effacer_rapport_test(&dossier);
    }
}
