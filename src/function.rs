use crate::{
    client::Progres,
    config::{Agent, Config, GlobalConfig, Input, RoleLike},
    utils::*,
};

use anyhow::{anyhow, bail, Context, Result};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

#[cfg(windows)]
const PATH_SEP: &str = ";";
#[cfg(not(windows))]
const PATH_SEP: &str = ":";

#[cfg_attr(not(test), allow(dead_code))]
pub fn eval_tool_calls(config: &GlobalConfig, calls: Vec<ToolCall>) -> Result<Vec<ToolResult>> {
    let calls = preparer_appels(calls)?;
    let valeurs = calls
        .into_iter()
        .map(|call| {
            let valeur = match call.eval(config) {
                Ok(value) => value,
                Err(err) => erreur_outil(&call.name, &err),
            };
            (call, valeur)
        })
        .collect();
    Ok(assembler(valeurs))
}

/// Comme `eval_tool_calls`, mais chaque outil tourne hors du runtime : l’interface reste
/// réactive pendant une commande longue ou une confirmation.
pub async fn eval_tool_calls_async(config: &GlobalConfig, calls: Vec<ToolCall>, abort: AbortSignal) -> Result<Vec<ToolResult>> {
    eval_tool_calls_with_progres(config, calls, None, abort).await
}

/// Comme `eval_tool_calls_async`, en diffusant en direct au TUI la sortie des commandes `cmd_run`.
pub async fn eval_tool_calls_with_progres(
    config: &GlobalConfig,
    calls: Vec<ToolCall>,
    progres: Option<tokio::sync::mpsc::UnboundedSender<Progres>>,
    abort: AbortSignal,
) -> Result<Vec<ToolResult>> {
    let calls = preparer_appels(calls)?;
    let mut valeurs = vec![];
    for call in calls {
        if abort.aborted() { bail!("Interrompu."); }
        if call.name == "sous_agent" && call.builtin_arguments(config).is_some() {
            let autorise = {
                let cfg = config.read();
                cfg.select_functions(&cfg.extract_role()).unwrap_or_default()
                    .iter().any(|declaration| declaration.name == "sous_agent")
            };
            if !autorise {
                valeurs.push((call, json!({"error": "Sous-agent non autorisé pour le rôle actif."})));
                continue;
            }
            let args = call.builtin_arguments(config).unwrap_or_default();
            let valeur = match executer_sous_agent(config, &args, progres.as_ref(), abort.clone()).await {
                Ok(v) => v,
                Err(err) => erreur_outil(&call.name, &err),
            };
            if abort.aborted() { bail!("Interrompu."); }
            valeurs.push((call, valeur));
            continue;
        }
        let config = config.clone();
        let progres = progres.clone();
        let couple = tokio::task::spawn_blocking(move || {
            let valeur = match call.eval_avec_progres(&config, progres.as_ref()) {
                Ok(value) => value,
                Err(err) => erreur_outil(&call.name, &err),
            };
            (call, valeur)
        })
        .await
        .context("Échec de l’exécution d’un outil")?;
        valeurs.push(couple);
    }
    Ok(assembler(valeurs))
}

const OUTILS_SOUS_AGENT: &[&str] = &["fs_read", "fs_list", "fs_grep", "fs_glob", "code_symboles", "code_usages", "git_lire"];

pub(crate) fn declarations_sous_agent() -> Vec<FunctionDeclaration> {
    builtin_declarations().into_iter()
        .filter(|f| OUTILS_SOUS_AGENT.contains(&f.name.as_str())).collect()
}

async fn executer_sous_agent(
    config: &GlobalConfig,
    args: &Value,
    progres: Option<&tokio::sync::mpsc::UnboundedSender<Progres>>,
    abort: AbortSignal,
) -> Result<Value> {
    let nom = arg_str(args, "agent", "sous_agent")?;
    if !matches!(nom, "analyst" | "plan") {
        bail!("Seuls les sous-agents analyst et plan sont autorisés.");
    }
    let mission = arg_str(args, "mission", "sous_agent")?.trim();
    if mission.is_empty() || mission.chars().count() > 4000 {
        bail!("La mission doit contenir entre 1 et 4 000 caractères.");
    }
    let mut agent = Agent::init(config, nom, abort.clone()).await?;
    // Une délégation ne doit pas transférer silencieusement des données vers
    // un autre fournisseur configuré pour l’agent appelé.
    let modele_parent = config.read().extract_role().model().clone();
    agent.set_model(modele_parent);
    let input = Input::from_str(config, mission, Some(agent.to_role()));
    let dossier = std::env::current_dir()?;
    executer_sous_agent_avec_input(config, nom, mission, input, &dossier, progres, abort).await
}

async fn executer_sous_agent_avec_input(
    config: &GlobalConfig,
    nom: &str,
    mission: &str,
    mut input: Input,
    dossier: &Path,
    progres: Option<&tokio::sync::mpsc::UnboundedSender<Progres>>,
    abort: AbortSignal,
) -> Result<Value> {
    input.isoler_outils();
    if let Some(tx) = progres {
        let _ = tx.send(Progres::Ligne(format!("↳ sous-agent {nom} · mission : {mission}")));
    }
    for tour in 1..=8 {
        if abort.aborted() { bail!("Sous-agent interrompu."); }
        let client = input.create_client()?;
        let sortie = tokio::select! {
            _ = wait_abort_signal(&abort) => bail!("Sous-agent interrompu."),
            sortie = client.chat_completions(input.clone()) => sortie?,
        };
        let mut appels = sortie.tool_calls;
        if appels.is_empty() {
            appels = crate::client::rattraper_appels_texte(&sortie.text, &input.tools_autorises());
        }
        if appels.is_empty() {
            let synthese: String = strip_think_tag(&sortie.text).trim().chars().take(4000).collect();
            if synthese.is_empty() { bail!("Le sous-agent n’a fourni aucune synthèse."); }
            let verification = crate::citations::rapport(&synthese, dossier);
            if nom == "analyst" { crate::citations::memoriser(&synthese, dossier); }
            else { crate::citations::memoriser_plan(&synthese, dossier); }
            return Ok(json!({"agent": nom, "synthese": synthese, "verification_citations": verification}));
        }
        let mut resultats = Vec::new();
        for appel in preparer_appels(appels)? {
            if abort.aborted() { bail!("Sous-agent interrompu."); }
            let valeur = if !OUTILS_SOUS_AGENT.contains(&appel.name.as_str()) {
                json!({"error": "Outil interdit au sous-agent en lecture seule."})
            } else {
                let arguments = if appel.arguments.is_object() {
                    Some(appel.arguments.clone())
                } else {
                    appel.arguments.as_str().and_then(|s| serde_json::from_str(s).ok())
                };
                match arguments {
                    Some(args) => {
                        let cfg = config.clone();
                        let outil = appel.name.clone();
                        tokio::task::spawn_blocking(move || {
                            check_tool_perm(&cfg, &outil, &args)
                                .and_then(|_| eval_builtin_tool(&cfg, &outil, &args, None))
                                .unwrap_or_else(|e| erreur_outil(&outil, &e))
                        }).await.context("Échec d’un outil du sous-agent")?
                    }
                    None => json!({"error": "Arguments invalides."}),
                }
            };
            if let Some(tx) = progres {
                let _ = tx.send(Progres::Ligne(format!("↳ [{tour}/8] ⚙ {}", appel.name)));
            }
            resultats.push(ToolResult::new(appel, valeur));
        }
        input = input.merge_tool_results(sortie.text, resultats);
    }
    bail!("Sous-agent arrêté après 8 tours sans synthèse finale.")
}

fn preparer_appels(calls: Vec<ToolCall>) -> Result<Vec<ToolCall>> {
    if calls.is_empty() {
        return Ok(calls);
    }
    let calls = ToolCall::dedup(calls);
    if calls.is_empty() {
        bail!("La requête a été interrompue car une boucle infinie d’appels de fonctions a été détectée.")
    }
    Ok(calls)
}

fn assembler(valeurs: Vec<(ToolCall, Value)>) -> Vec<ToolResult> {
    let mut output = vec![];
    let mut is_all_null = true;
    for (call, mut result) in valeurs {
        if result.is_null() {
            result = json!("DONE");
        } else {
            is_all_null = false;
        }
        output.push(ToolResult::new(call, result));
    }
    if is_all_null {
        vec![]
    } else {
        output
    }
}

/// Erreur d’outil normalisée pour le modèle : outil, message exact et piste courte.
fn erreur_outil(nom: &str, err: &anyhow::Error) -> Value {
    json!({
        "outil": nom,
        "error": format!("{err:#}"),
        "piste": piste_erreur(nom),
    })
}

fn piste_erreur(nom: &str) -> &'static str {
    match nom {
        "fs_read" | "fs_list" | "fs_edit" | "fs_write" => {
            "Vérifier le chemin et les permissions du dossier courant."
        }
        "cmd_run" => "Vérifier la commande, le dossier courant et le niveau .perm rwx-.",
        _ => "Vérifier les arguments de l’outil et le niveau de permission.",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ToolResult {
    pub call: ToolCall,
    pub output: Value,
}

impl ToolResult {
    pub fn new(call: ToolCall, output: Value) -> Self {
        Self { call, output }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Functions {
    declarations: Vec<FunctionDeclaration>,
}

impl Functions {
    pub fn init(declarations_path: &Path) -> Result<Self> {
        let declarations: Vec<FunctionDeclaration> = if declarations_path.exists() {
            let ctx = || {
                format!(
                    "Échec du chargement des fonctions à {}",
                    declarations_path.display()
                )
            };
            let content = fs::read_to_string(declarations_path).with_context(ctx)?;
            serde_json::from_str(&content).with_context(ctx)?
        } else {
            vec![]
        };

        Ok(Self { declarations })
    }

    /// Ajoute des déclarations sans doublon de nom.
    pub fn ajouter(&mut self, nouvelles: Vec<FunctionDeclaration>) {
        for declaration in nouvelles {
            if !self.contains(&declaration.name) {
                self.declarations.push(declaration);
            }
        }
    }

    /// Remplace toutes les déclarations dont le nom commence par `prefixe` (rechargement MCP à chaud).
    pub fn remplacer_prefixe(&mut self, prefixe: &str, nouvelles: Vec<FunctionDeclaration>) {
        self.declarations.retain(|d| !d.name.starts_with(prefixe));
        self.ajouter(nouvelles);
    }

    pub fn find(&self, name: &str) -> Option<&FunctionDeclaration> {
        self.declarations.iter().find(|v| v.name == name)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.declarations.iter().any(|v| v.name == name)
    }

    pub fn declarations(&self) -> &[FunctionDeclaration] {
        &self.declarations
    }

    pub fn is_empty(&self) -> bool {
        self.declarations.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionDeclaration {
    pub name: String,
    pub description: String,
    pub parameters: JsonSchema,
    #[serde(skip_serializing, default)]
    pub agent: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonSchema {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub type_value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub properties: Option<IndexMap<String, JsonSchema>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<Box<JsonSchema>>,
    #[serde(rename = "anyOf", skip_serializing_if = "Option::is_none")]
    pub any_of: Option<Vec<JsonSchema>>,
    #[serde(rename = "enum", skip_serializing_if = "Option::is_none")]
    pub enum_value: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<Vec<String>>,
}

impl JsonSchema {
    pub fn is_empty_properties(&self) -> bool {
        match &self.properties {
            Some(v) => v.is_empty(),
            None => true,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ToolCall {
    pub name: String,
    pub arguments: Value,
    pub id: Option<String>,
}

type CallConfig = (String, String, Vec<String>, HashMap<String, String>);

impl ToolCall {
    pub fn dedup(calls: Vec<Self>) -> Vec<Self> {
        let mut new_calls = vec![];
        let mut seen_ids = HashSet::new();

        for call in calls.into_iter().rev() {
            if let Some(id) = &call.id {
                if !seen_ids.contains(id) {
                    seen_ids.insert(id.clone());
                    new_calls.push(call);
                }
            } else {
                new_calls.push(call);
            }
        }

        new_calls.reverse();
        new_calls
    }

    pub fn new(name: String, arguments: Value, id: Option<String>) -> Self {
        Self {
            name,
            arguments,
            id,
        }
    }

    fn builtin_arguments(&self, config: &GlobalConfig) -> Option<Value> {
        if !is_builtin_tool(&self.name) {
            return None;
        }
        {
            let cfg = config.read();
            // Un outil externe installé par l’utilisateur garde la priorité.
            if cfg.functions.contains(&self.name) {
                return None;
            }
            if let Some(agent) = &cfg.agent {
                if agent.functions().contains(&self.name) {
                    return None;
                }
            }
        }
        if self.arguments.is_object() {
            Some(self.arguments.clone())
        } else if let Some(arguments) = self.arguments.as_str() {
            serde_json::from_str(arguments).ok()
        } else {
            None
        }
    }

    pub fn eval(&self, config: &GlobalConfig) -> Result<Value> {
        self.eval_avec_progres(config, None)
    }

    pub fn eval_avec_progres(
        &self,
        config: &GlobalConfig,
        progres: Option<&tokio::sync::mpsc::UnboundedSender<Progres>>,
    ) -> Result<Value> {
        if crate::mcp::est_outil(&self.name) {
            mcp_autorise(config.read().perm_level(), &self.name)?;
            let resume = crate::mcp::resume_appel(&self.name, &self.arguments);
            if !confirmer_avec_session(
                "Utiliser cet outil MCP ?",
                &resume,
                &format!("mcp:{}", self.name),
            ) {
                bail!("Outil MCP refusé par l’utilisateur : {}", self.name);
            }
            return crate::mcp::appeler(&self.name, &self.arguments);
        }
        if let Some(args) = self.builtin_arguments(config) {
            check_tool_perm(config, &self.name, &args)?;
            return eval_builtin_tool(config, &self.name, &args, progres);
        }

        let (call_name, cmd_name, mut cmd_args, envs) = match &config.read().agent {
            Some(agent) => self.extract_call_config_from_agent(config, agent)?,
            None => self.extract_call_config_from_config(config)?,
        };

        let json_data = if self.arguments.is_object() {
            self.arguments.clone()
        } else if let Some(arguments) = self.arguments.as_str() {
            let arguments: Value = serde_json::from_str(arguments).map_err(|_| {
                anyhow!("L’appel '{call_name}' a des arguments invalides : {arguments}")
            })?;
            arguments
        } else {
            bail!(
                "L’appel '{call_name}' a des arguments invalides : {}",
                self.arguments
            );
        };

        check_tool_perm(config, &self.name, &json_data)?;

        cmd_args.push(json_data.to_string());

        let output = match run_llm_function(cmd_name, cmd_args, envs)? {
            Some(contents) => serde_json::from_str(&contents)
                .ok()
                .unwrap_or_else(|| json!({"output": contents})),
            None => Value::Null,
        };

        Ok(output)
    }

    fn extract_call_config_from_agent(
        &self,
        config: &GlobalConfig,
        agent: &Agent,
    ) -> Result<CallConfig> {
        let function_name = self.name.clone();
        match agent.functions().find(&function_name) {
            Some(function) => {
                let agent_name = agent.name().to_string();
                if function.agent {
                    Ok((
                        format!("{agent_name}-{function_name}"),
                        agent_name,
                        vec![function_name],
                        agent.variable_envs(),
                    ))
                } else {
                    Ok((
                        function_name.clone(),
                        function_name,
                        vec![],
                        Default::default(),
                    ))
                }
            }
            None => self.extract_call_config_from_config(config),
        }
    }

    fn extract_call_config_from_config(&self, config: &GlobalConfig) -> Result<CallConfig> {
        let function_name = self.name.clone();
        match config.read().functions.contains(&function_name) {
            true => Ok((
                function_name.clone(),
                function_name,
                vec![],
                Default::default(),
            )),
            false => bail!("Appel inattendu : {function_name} {}", self.arguments),
        }
    }
}

pub fn run_llm_function(
    cmd_name: String,
    cmd_args: Vec<String>,
    mut envs: HashMap<String, String>,
) -> Result<Option<String>> {
    let prompt = format!("Call {cmd_name} {}", cmd_args.join(" "));

    let mut bin_dirs: Vec<PathBuf> = vec![];
    if cmd_args.len() > 1 {
        let dir = Config::agent_functions_dir(&cmd_name).join("bin");
        if dir.exists() {
            bin_dirs.push(dir);
        }
    }
    bin_dirs.push(Config::functions_bin_dir());
    let current_path = std::env::var("PATH").context("Variable d’environnement PATH absente")?;
    let prepend_path = bin_dirs
        .iter()
        .map(|v| format!("{}{PATH_SEP}", v.display()))
        .collect::<Vec<_>>()
        .join("");
    envs.insert("PATH".into(), format!("{prepend_path}{current_path}"));

    let temp_file = temp_file("-eval-", "");
    envs.insert("LLM_OUTPUT".into(), temp_file.display().to_string());

    #[cfg(windows)]
    let cmd_name = polyfill_cmd_name(&cmd_name, &bin_dirs);
    if *IS_STDOUT_TERMINAL {
        println!("{}", dimmed_text(&prompt));
    }
    let exit_code = run_command(&cmd_name, &cmd_args, Some(envs))
        .map_err(|err| anyhow!("Impossible d’exécuter {cmd_name}, {err}"))?;
    if exit_code != 0 {
        bail!("L’appel d’outil s’est terminé avec {exit_code}");
    }
    let mut output = None;
    if temp_file.exists() {
        let contents =
            fs::read_to_string(temp_file).context("Échec de la récupération de la sortie de l’appel d’outil")?;
        if !contents.is_empty() {
            output = Some(contents);
        }
    };
    Ok(output)
}

pub fn is_builtin_tool(name: &str) -> bool {
    matches!(
        name,
        "fs_read"
            | "fs_write"
            | "fs_edit"
            | "fs_multi_edit"
            | "fs_list"
            | "fs_grep"
            | "fs_glob"
            | "code_symboles"
            | "code_usages"
            | "sous_agent"
            | "memoire_projet"
            | "git_lire"
            | "cmd_run"
            | "todo"
    )
}

fn schema(properties: Vec<(&str, &str, &str)>, required: &[&str]) -> JsonSchema {
    JsonSchema {
        type_value: Some("object".to_string()),
        description: None,
        properties: Some(
            properties
                .into_iter()
                .map(|(name, ty, description)| {
                    (
                        name.to_string(),
                        JsonSchema {
                            type_value: Some(ty.to_string()),
                            description: Some(description.to_string()),
                            properties: None,
                            items: None,
                            any_of: None,
                            enum_value: None,
                            default: None,
                            required: None,
                        },
                    )
                })
                .collect(),
        ),
        items: None,
        any_of: None,
        enum_value: None,
        default: None,
        required: Some(required.iter().map(|v| v.to_string()).collect()),
    }
}

pub fn builtin_declarations() -> Vec<FunctionDeclaration> {
    vec![
        FunctionDeclaration {
            name: "sous_agent".to_string(),
            description: "Déléguer une recherche en lecture seule à analyst ou plan dans un contexte isolé.".to_string(),
            parameters: schema(vec![("agent", "string", "analyst ou plan"), ("mission", "string", "Question précise")], &["agent", "mission"]),
            agent: false,
        },
        FunctionDeclaration {
            name: "fs_read".to_string(),
            description: "Lire le contenu d’un fichier texte".to_string(),
            parameters: schema(
                vec![
                    ("path", "string", "Chemin du fichier à lire"),
                    ("debut", "integer", "Premier numéro de ligne à lire (à partir de 1) ; avec fin, les lignes sont numérotées"),
                    ("fin", "integer", "Dernier numéro de ligne inclus (défaut : 200 lignes après debut)"),
                ],
                &["path"],
            ),
            agent: false,
        },
        FunctionDeclaration {
            name: "fs_write".to_string(),
            description: "Écrire (créer ou remplacer) un fichier avec le contenu fourni".to_string(),
            parameters: schema(
                vec![
                    ("path", "string", "Chemin du fichier à écrire"),
                    ("content", "string", "Contenu complet du fichier"),
                ],
                &["path", "content"],
            ),
            agent: false,
        },
        FunctionDeclaration {
            name: "fs_edit".to_string(),
            description: "Remplacer un texte existant par un nouveau texte dans un fichier".to_string(),
            parameters: schema(
                vec![
                    ("path", "string", "Chemin du fichier à modifier"),
                    ("old", "string", "Texte existant à remplacer"),
                    ("new", "string", "Texte de remplacement"),
                    ("toutes", "boolean", "Remplacer chaque occurrence (défaut : false, refusé si le texte apparaît plusieurs fois)"),
                ],
                &["path", "old", "new"],
            ),
            agent: false,
        },
        FunctionDeclaration {
            name: "fs_multi_edit".to_string(),
            description: "Appliquer plusieurs remplacements dans un même fichier en une seule opération atomique (tout-ou-rien, un seul point .undo et une seule vérification .check).".to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                description: None,
                properties: Some(IndexMap::from([
                    (
                        "path".to_string(),
                        JsonSchema {
                            type_value: Some("string".to_string()),
                            description: Some("Chemin du fichier à modifier".to_string()),
                            properties: None,
                            items: None,
                            any_of: None,
                            enum_value: None,
                            default: None,
                            required: None,
                        },
                    ),
                    (
                        "modifications".to_string(),
                        JsonSchema {
                            type_value: Some("array".to_string()),
                            description: Some("Liste ordonnée d’objets {old, new, toutes}".to_string()),
                            properties: None,
                            items: Some(Box::new(schema(
                                vec![
                                    ("old", "string", "Texte existant à remplacer"),
                                    ("new", "string", "Texte de remplacement"),
                                    ("toutes", "boolean", "Remplacer toutes les occurrences (défaut : false)"),
                                ],
                                &["old", "new"],
                            ))),
                            any_of: None,
                            enum_value: None,
                            default: None,
                            required: None,
                        },
                    ),
                ])),
                items: None,
                any_of: None,
                enum_value: None,
                default: None,
                required: Some(vec!["path".to_string(), "modifications".to_string()]),
            },
            agent: false,
        },
        FunctionDeclaration {
            name: "cmd_run".to_string(),
            description: "Exécuter une commande shell dans le dossier courant. L’utilisateur doit confirmer chaque commande. Disponible au niveau .perm rwx- seulement.".to_string(),
            parameters: schema(
                vec![("commande", "string", "Commande shell à exécuter, par exemple « cargo test »")],
                &["commande"],
            ),
            agent: false,
        },
        FunctionDeclaration {
            name: "fs_list".to_string(),
            description: "Lister les fichiers et sous-dossiers d’un répertoire (récursif par défaut, ignore target/.git/node_modules)".to_string(),
            parameters: schema(
                vec![
                    ("path", "string", "Répertoire à lister (défaut : répertoire courant)"),
                    ("recursif", "boolean", "Lister aussi tous les sous-dossiers (défaut : true)"),
                ],
                &[],
            ),
            agent: false,
        },
        FunctionDeclaration {
            name: "fs_grep".to_string(),
            description: "Chercher un texte dans les fichiers d’un dossier : renvoie fichier:ligne et la ligne (avec lignes de contexte optionnelles). Ignore les dossiers générés et les fichiers binaires.".to_string(),
            parameters: schema(
                vec![
                    ("motif", "string", "Texte à chercher (recherche littérale)"),
                    ("path", "string", "Dossier ou fichier où chercher (défaut : dossier courant)"),
                    ("insensible", "boolean", "Ignorer la casse (défaut : false)"),
                    ("contexte", "integer", "Lignes de contexte avant et après chaque correspondance (0 à 5, défaut : 0)"),
                ],
                &["motif"],
            ),
            agent: false,
        },
        FunctionDeclaration {
            name: "fs_glob".to_string(),
            description: "Trouver des fichiers par motif glob (ex. « *.rs », « src/**/*.yaml »), triés du plus récemment modifié au plus ancien.".to_string(),
            parameters: schema(
                vec![
                    ("motif", "string", "Motif glob, par exemple « *.rs » ou « assets/**/index.yaml »"),
                    ("path", "string", "Dossier racine (défaut : dossier courant)"),
                ],
                &["motif"],
            ),
            agent: false,
        },
        FunctionDeclaration {
            name: "code_symboles".to_string(),
            description: "Extraire le squelette structurel (fonctions, structures, classes, traits, modules) d’un fichier ou d’un dossier avec fichier:ligne.".to_string(),
            parameters: schema(
                vec![("path", "string", "Fichier ou dossier à cartographier (défaut : dossier courant)")],
                &[],
            ),
            agent: false,
        },
        FunctionDeclaration {
            name: "code_usages".to_string(),
            description: "Repérer où un symbole (fonction, structure, classe…) est défini et où il est utilisé dans le code, au mot entier : sépare les définitions des usages et ignore les lignes de commentaire.".to_string(),
            parameters: schema(
                vec![
                    ("symbole", "string", "Nom exact du symbole, par exemple « executer_commande » ou « Verdict »"),
                    ("path", "string", "Fichier ou dossier à parcourir (défaut : dossier courant)"),
                ],
                &["symbole"],
            ),
            agent: false,
        },
        FunctionDeclaration {
            name: "memoire_projet".to_string(),
            description: "Consulter ou compléter la mémoire durable de ce projet (décisions, pièges, commandes de test) entre les sessions. Actions : lire, noter (note), remplacer (fiche), effacer. Aucun secret.".to_string(),
            parameters: schema(
                vec![
                    ("action", "string", "lire, noter, remplacer ou effacer"),
                    ("note", "string", "Texte d’une note courte (pour noter) ou fiche complète, une note par ligne (pour remplacer)"),
                ],
                &["action"],
            ),
            agent: false,
        },
        FunctionDeclaration {
            name: "git_lire".to_string(),
            description: "Lire l’historique Git en lecture seule : log, diff, show, blame ou status. Aucune écriture.".to_string(),
            parameters: schema(
                vec![
                    ("action", "string", "log, diff, show, blame ou status"),
                    ("fichier", "string", "Fichier concerné (optionnel, requis pour blame)"),
                    ("revision", "string", "Révision, par exemple HEAD~3 ou un hash (optionnel, non pour status)"),
                ],
                &["action"],
            ),
            agent: false,
        },
        FunctionDeclaration {
            name: "todo".to_string(),
            description: "Mettre à jour la liste de tâches de la demande en cours (remplace la liste précédente). Une tâche par ligne : « - [ ] à faire », « - [~] en cours », « - [x] fait ».".to_string(),
            parameters: schema(
                vec![("liste", "string", "Liste des tâches, une par ligne, au format ci-dessus")],
                &["liste"],
            ),
            agent: false,
        },
    ]
}

fn arg_str<'a>(args: &'a Value, key: &str, tool: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Argument manquant : '{key}' pour {tool}"))
}

fn eval_builtin_tool(
    config: &GlobalConfig,
    name: &str,
    args: &Value,
    progres: Option<&tokio::sync::mpsc::UnboundedSender<Progres>>,
) -> Result<Value> {
    match name {
        "fs_read" => {
            let path = arg_str(args, "path", name)?.trim();
            let cible = Path::new(path);
            config.read().perm_guard_read(cible)?;
            if cible.is_dir() {
                let mut entries: Vec<String> = vec![];
                let mut tronque = false;
                lister_dossier(cible, "", true, 0, &mut entries, &mut tronque)
                    .with_context(|| format!("Impossible de lister le répertoire '{path}'"))?;
                entries.sort();
                return Ok(json!({
                    "path": path,
                    "est_repertoire": true,
                    "entries": entries,
                    "tronque": tronque,
                    "note": format!("'{path}' est un répertoire : voici ses fichiers et sous-dossiers. Appelez fs_read sur chaque fichier à lire.")
                }));
            }
            let content = fs::read_to_string(cible)
                .with_context(|| format!("Impossible de lire le fichier '{path}'"))?;
            let debut = args.get("debut").and_then(|v| v.as_u64());
            let fin = args.get("fin").and_then(|v| v.as_u64());
            if debut.is_some() || fin.is_some() {
                return lire_lignes(path, &content, debut, fin);
            }
            let total = content.chars().count();
            let lignes_total = content.lines().count();
            let content: String = content.chars().take(LECTURE_MAX_CARACTERES).collect();
            if total > LECTURE_MAX_CARACTERES {
                return Ok(json!({
                    "path": path,
                    "content": content,
                    "tronque": true,
                    "lignes_total": lignes_total,
                    "avertissement": format!(
                        "Fichier tronqué : {LECTURE_MAX_CARACTERES} caractères sur {total}. Relisez une partie avec debut et fin (numéros de lignes)."
                    )
                }));
            }
            Ok(json!({"path": path, "content": content, "lignes_total": lignes_total}))
        }
        "fs_write" => {
            let path = arg_str(args, "path", name)?;
            let content = arg_str(args, "content", name)?;
            config.read().perm_guard_write(Path::new(path))?;
            crate::snapshot::avant_ecriture(Path::new(path));
            if let Some(parent) = Path::new(path).parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            fs::write(path, content)
                .with_context(|| format!("Impossible d’écrire le fichier '{path}'"))?;
            let mut sortie = json!({"path": path, "written": content.len()});
            if let Some(verification) = crate::check::lancer() {
                sortie["verification"] = json!(verification);
            }
            Ok(sortie)
        }
        "fs_edit" => {
            let path = arg_str(args, "path", name)?;
            let old = args
                .get("old")
                .or_else(|| args.get("old_text"))
                .or_else(|| args.get("search"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("Argument manquant : 'old' pour fs_edit"))?;
            let new = args
                .get("new")
                .or_else(|| args.get("new_text"))
                .or_else(|| args.get("replace"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("Argument manquant : 'new' pour fs_edit"))?;
            config.read().perm_guard_write(Path::new(path))?;
            let content = fs::read_to_string(path)
                .with_context(|| format!("Impossible de lire le fichier '{path}'"))?;
            let toutes = args.get("toutes").and_then(|v| v.as_bool()).unwrap_or(false);
            let (updated, count, methode) =
                remplacer_intelligent(&content, old, new, toutes, path, "")?;
            crate::snapshot::avant_ecriture(Path::new(path));
            fs::write(path, &updated)
                .with_context(|| format!("Impossible d’écrire le fichier '{path}'"))?;
            let mut sortie = json!({"path": path, "replacements": count, "methode": methode});
            if let Some(verification) = crate::check::lancer() {
                sortie["verification"] = json!(verification);
            }
            Ok(sortie)
        }
        "fs_multi_edit" => {
            let path = arg_str(args, "path", name)?;
            let modifications_val = match args.get("modifications") {
                Some(Value::Array(arr)) => arr.clone(),
                Some(Value::String(s)) => serde_json::from_str::<Vec<Value>>(s)
                    .map_err(|_| anyhow!("'modifications' doit être un tableau JSON d’objets {{old, new}}"))?,
                _ => bail!("Argument manquant ou invalide : 'modifications' (tableau) pour fs_multi_edit"),
            };
            if modifications_val.is_empty() {
                bail!("'modifications' ne peut pas être vide pour fs_multi_edit");
            }
            config.read().perm_guard_write(Path::new(path))?;
            let mut courant = fs::read_to_string(path)
                .with_context(|| format!("Impossible de lire le fichier '{path}'"))?;
            let mut total_remplacements = 0usize;
            for (idx, item) in modifications_val.iter().enumerate() {
                let numero = idx + 1;
                let old = item
                    .get("old")
                    .or_else(|| item.get("old_text"))
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Modification #{numero} : champ 'old' manquant"))?;
                if old.is_empty() {
                    bail!("Modification #{numero} : 'old' ne peut pas être vide");
                }
                let new = item
                    .get("new")
                    .or_else(|| item.get("new_text"))
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Modification #{numero} : champ 'new' manquant"))?;
                let toutes = item.get("toutes").and_then(|v| v.as_bool()).unwrap_or(false);
                let prefixe_err = format!(
                    "Modification #{numero} annulée (aucune écriture effectuée) : "
                );
                let (nouveau, count, _) =
                    remplacer_intelligent(&courant, old, new, toutes, path, &prefixe_err)?;
                courant = nouveau;
                total_remplacements += count;
            }
            crate::snapshot::avant_ecriture(Path::new(path));
            fs::write(path, &courant)
                .with_context(|| format!("Impossible d’écrire le fichier '{path}'"))?;
            let mut sortie = json!({
                "path": path,
                "modifications_appliquees": modifications_val.len(),
                "replacements": total_remplacements,
            });
            if let Some(verification) = crate::check::lancer() {
                sortie["verification"] = json!(verification);
            }
            Ok(sortie)
        }
        "fs_grep" => {
            let motif = arg_str(args, "motif", name)?;
            if motif.is_empty() {
                bail!("motif vide pour fs_grep");
            }
            let racine = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            config.read().perm_guard_read(Path::new(racine))?;
            let insensible = args.get("insensible").and_then(|v| v.as_bool()).unwrap_or(false);
            let contexte = args
                .get("contexte")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                .min(5) as usize;
            let motif_cherche = if insensible { motif.to_lowercase() } else { motif.to_string() };
            let mut trouves: Vec<String> = vec![];
            let mut correspondances = 0usize;
            let mut parcourus = 0usize;
            let mut tronque = false;
            parcourir_fichiers(Path::new(racine), 0, &mut |fichier| {
                if fs::metadata(fichier).map(|m| m.len()).unwrap_or(0) > GREP_TAILLE_MAX {
                    return true;
                }
                // Fichier binaire ou non UTF-8 : ignoré.
                let Ok(texte) = fs::read_to_string(fichier) else {
                    return true;
                };
                if texte.contains('\0') {
                    return true;
                }
                parcourus += 1;
                let lignes: Vec<&str> = texte.lines().collect();
                let mut indices_match: Vec<usize> = vec![];
                for (numero, ligne) in lignes.iter().enumerate() {
                    let cible = if insensible { ligne.to_lowercase() } else { (*ligne).to_string() };
                    if cible.contains(&motif_cherche) {
                        indices_match.push(numero);
                        correspondances += 1;
                        if correspondances >= GREP_RESULTATS_MAX {
                            tronque = true;
                            break;
                        }
                    }
                }
                if indices_match.is_empty() {
                    return !tronque;
                }
                if contexte == 0 {
                    for numero in indices_match {
                        let extrait: String = lignes[numero].chars().take(LIGNE_RESULTAT_MAX).collect();
                        trouves.push(format!("{}:{}: {extrait}", fichier.display(), numero + 1));
                    }
                } else {
                    let ensemble: HashSet<usize> = indices_match.iter().copied().collect();
                    let mut plages: Vec<(usize, usize)> = vec![];
                    for &m in &indices_match {
                        let deb = m.saturating_sub(contexte);
                        let fin = (m + contexte).min(lignes.len().saturating_sub(1));
                        if let Some(derniere) = plages.last_mut() {
                            if deb <= derniere.1 + 1 {
                                derniere.1 = derniere.1.max(fin);
                                continue;
                            }
                        }
                        plages.push((deb, fin));
                    }
                    for (idx_p, (deb, fin)) in plages.into_iter().enumerate() {
                        if idx_p > 0 {
                            trouves.push("--".to_string());
                        }
                        for i in deb..=fin {
                            let extrait: String = lignes[i].chars().take(LIGNE_RESULTAT_MAX).collect();
                            let sep = if ensemble.contains(&i) { ':' } else { '-' };
                            trouves.push(format!("{}{sep}{}{sep} {extrait}", fichier.display(), i + 1));
                        }
                    }
                }
                !tronque
            });
            Ok(json!({
                "motif": motif,
                "resultats": trouves,
                "correspondances": correspondances,
                "fichiers_parcourus": parcourus,
                "tronque": tronque,
            }))
        }
        "fs_glob" => {
            let motif = arg_str(args, "motif", name)?;
            if motif.trim().is_empty() {
                bail!("motif vide pour fs_glob");
            }
            let racine_str = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            let racine = Path::new(racine_str);
            config.read().perm_guard_read(racine)?;
            let mut candidats: Vec<(std::time::SystemTime, String)> = vec![];
            parcourir_fichiers(racine, 0, &mut |fichier| {
                let relatif = fichier
                    .strip_prefix(racine)
                    .unwrap_or(fichier)
                    .to_string_lossy()
                    .replace('\\', "/");
                let affichable = if racine_str == "." {
                    relatif.clone()
                } else {
                    fichier.to_string_lossy().replace('\\', "/")
                };
                if correspond_glob(motif, &relatif) {
                    let mtime = fs::metadata(fichier)
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    candidats.push((mtime, affichable));
                }
                true
            });
            candidats.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let tronque = candidats.len() > GLOB_RESULTATS_MAX;
            let fichiers: Vec<String> = candidats
                .into_iter()
                .take(GLOB_RESULTATS_MAX)
                .map(|(_, chemin)| chemin)
                .collect();
            Ok(json!({
                "motif": motif,
                "fichiers": fichiers,
                "tronque": tronque,
            }))
        }
        "code_symboles" => {
            let racine = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            config.read().perm_guard_read(Path::new(racine))?;
            let mut symboles: Vec<String> = vec![];
            let mut parcourus = 0usize;
            let mut tronque = false;
            parcourir_fichiers(Path::new(racine), 0, &mut |fichier| {
                let Some(ext) = fichier.extension().and_then(|e| e.to_str()) else {
                    return true;
                };
                if !matches!(
                    ext,
                    "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "c" | "h" | "cpp" | "hpp"
                ) {
                    return true;
                }
                if fs::metadata(fichier).map(|m| m.len()).unwrap_or(0) > GREP_TAILLE_MAX {
                    return true;
                }
                let Ok(texte) = fs::read_to_string(fichier) else {
                    return true;
                };
                if texte.contains('\0') {
                    return true;
                }
                parcourus += 1;
                for (numero, ligne) in texte.lines().enumerate() {
                    if let Some(signature) = extraire_symbole_ligne(ext, ligne) {
                        symboles.push(format!("{}:{}: {signature}", fichier.display(), numero + 1));
                        if symboles.len() >= SYMBOLES_MAX {
                            tronque = true;
                            return false;
                        }
                    }
                }
                true
            });
            Ok(json!({
                "path": racine,
                "symboles": symboles,
                "fichiers_parcourus": parcourus,
                "tronque": tronque,
            }))
        }
        "memoire_projet" => {
            let action = arg_str(args, "action", name)?;
            let note = args.get("note").and_then(|v| v.as_str()).unwrap_or("");
            let dossier = std::env::current_dir().context("Dossier courant introuvable")?;
            let store = crate::memoire::dossier_stockage();
            match action {
                "lire" => {
                    let notes = crate::memoire::lire_notes(&store, &dossier);
                    Ok(json!({"notes": notes}))
                }
                "noter" => Ok(json!({"resultat": crate::memoire::noter(&store, &dossier, note)?})),
                "remplacer" => Ok(json!({"resultat": crate::memoire::remplacer(&store, &dossier, note)?})),
                "effacer" => Ok(json!({"resultat": crate::memoire::effacer(&store, &dossier)?})),
                autre => bail!("action inconnue pour memoire_projet : {autre} (lire, noter, remplacer, effacer)"),
            }
        }
        "code_usages" => {
            let symbole = arg_str(args, "symbole", name)?.trim();
            if symbole.is_empty() {
                bail!("symbole vide pour code_usages");
            }
            if !symbole.chars().all(|c| c.is_alphanumeric() || c == '_') {
                bail!("symbole invalide pour code_usages : « {symbole} » (identifiant simple attendu)");
            }
            let racine = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            config.read().perm_guard_read(Path::new(racine))?;
            let mut definitions: Vec<String> = vec![];
            let mut usages: Vec<String> = vec![];
            let mut tronque = false;
            parcourir_fichiers(Path::new(racine), 0, &mut |fichier| {
                let Some(ext) = fichier.extension().and_then(|e| e.to_str()) else {
                    return true;
                };
                if !est_extension_source(ext) {
                    return true;
                }
                if fs::metadata(fichier).map(|m| m.len()).unwrap_or(0) > GREP_TAILLE_MAX {
                    return true;
                }
                let Ok(texte) = fs::read_to_string(fichier) else {
                    return true;
                };
                if texte.contains('\0') {
                    return true;
                }
                for (numero, ligne) in texte.lines().enumerate() {
                    if ligne_est_commentaire(ext, ligne) {
                        continue;
                    }
                    if !est_occurrence_mot_entier(ligne, symbole) {
                        continue;
                    }
                    let extrait: String = ligne.trim().chars().take(LIGNE_RESULTAT_MAX).collect();
                    let entree = format!("{}:{}: {extrait}", fichier.display(), numero + 1);
                    if est_declaration_symbole(ext, ligne, symbole) {
                        if definitions.len() >= USAGES_MAX_DEFINITIONS {
                            tronque = true;
                        } else {
                            definitions.push(entree);
                        }
                    } else if usages.len() >= USAGES_MAX_APPELS {
                        tronque = true;
                    } else {
                        usages.push(entree);
                    }
                }
                true
            });
            Ok(json!({
                "symbole": symbole,
                "path": racine,
                "definitions": definitions,
                "usages": usages,
                "tronque": tronque,
            }))
        }
        "git_lire" => {
            let action = arg_str(args, "action", name)?;
            let (sous_commande, mut arguments): (&str, Vec<String>) = match action {
                "log" => ("log", vec!["--oneline".into(), "-n".into(), "30".into()]),
                "diff" => ("diff", vec!["--no-ext-diff".into(), "--no-color".into()]),
                "show" => ("show", vec!["--no-ext-diff".into(), "--no-color".into(), "--stat".into()]),
                "blame" => ("blame", vec![]),
                "status" => ("status", vec!["--short".into(), "--branch".into()]),
                autre => bail!("action inconnue pour git_lire : {autre} (log, diff, show, blame, status)"),
            };
            if let Some(revision) = args.get("revision").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
                if action == "status" {
                    bail!("status n’accepte pas de révision");
                }
                // Pas d’option déguisée en révision (--output, etc.).
                if revision.starts_with('-') || revision.chars().any(char::is_whitespace) {
                    bail!("révision refusée : {revision}");
                }
                arguments.push(revision.to_string());
            }
            let fichier = args.get("fichier").and_then(|v| v.as_str()).filter(|v| !v.is_empty());
            if action == "blame" && fichier.is_none() {
                bail!("blame demande un fichier");
            }
            if let Some(fichier) = fichier {
                if fichier.starts_with('-') {
                    bail!("fichier refusé : {fichier}");
                }
                config.read().perm_guard_read(Path::new(fichier))?;
                arguments.push("--".into());
                arguments.push(fichier.to_string());
            }
            let sortie = Command::new("git")
                .arg("--no-pager")
                .arg(sous_commande)
                .args(&arguments)
                .env("GIT_PAGER", "cat")
                .env("GIT_TERMINAL_PROMPT", "0")
                .stdin(Stdio::null())
                .output()
                .context("Impossible de lancer git (est-il installé, et le dossier est-il un dépôt ?)")?;
            let texte = format!(
                "{}{}",
                String::from_utf8_lossy(&sortie.stdout),
                String::from_utf8_lossy(&sortie.stderr)
            );
            let tronque = texte.chars().count() > COMMANDE_SORTIE_MAX;
            let texte: String = texte.chars().take(COMMANDE_SORTIE_MAX).collect();
            Ok(json!({
                "action": action,
                "code": sortie.status.code().unwrap_or(-1),
                "sortie": texte,
                "tronque": tronque,
            }))
        }
        "fs_list" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".").trim();
            let path = if path.is_empty() { "." } else { path };
            config.read().perm_guard_read(Path::new(path))?;
            let recursif = args.get("recursif").and_then(|v| v.as_bool()).unwrap_or(true);
            let mut entries: Vec<String> = vec![];
            let mut tronque = false;
            lister_dossier(Path::new(path), "", recursif, 0, &mut entries, &mut tronque)
                .with_context(|| format!("Impossible de lister le répertoire '{path}'"))?;
            entries.sort();
            if tronque {
                return Ok(json!({
                    "path": path,
                    "entries": entries,
                    "tronque": true,
                    "avertissement": format!("Liste limitée à {LISTE_MAX_ENTREES} entrées. Listez un sous-dossier précis.")
                }));
            }
            Ok(json!({"path": path, "entries": entries}))
        }
        "todo" => {
            let liste = arg_str(args, "liste", name)?;
            let taches = crate::todo::analyser(liste)?;
            let total = taches.len();
            crate::todo::definir(taches);
            let (fait, _) = crate::todo::avancement();
            Ok(json!({"taches": total, "terminees": fait}))
        }
        "cmd_run" => {
            let commande = arg_str(args, "commande", name)?;
            let level = config.read().perm_level().to_string();
            if level != "rwx-" {
                bail!("Exécution refusée : le niveau .perm est {level}, rwx- est requis pour lancer une commande.");
            }
            if !confirmer_commande(commande) {
                bail!("Commande refusée par l’utilisateur : {commande}");
            }
            match progres {
                Some(progres) => executer_commande_en_direct(commande, progres),
                None => executer_commande(commande),
            }
        }
        _ => bail!("Outil intégré inconnu : {name}"),
    }
}

/// Délai maximal d’une commande lancée par l’agent.
const COMMANDE_DELAI: Duration = Duration::from_secs(300);
/// Taille maximale de la sortie renvoyée au modèle ; la fin est conservée (erreurs de build).
const COMMANDE_SORTIE_MAX: usize = 20_000;

/// Autorisations accordées « pour cette session » : une commande exacte ou un outil MCP.
static AUTORISES_SESSION: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

fn autorise_pour_session(cle: &str) -> bool {
    AUTORISES_SESSION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(cle)
}

fn memoriser_pour_session(cle: &str) {
    AUTORISES_SESSION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(cle.to_string());
}

#[cfg(test)]
pub(crate) fn autoriser_commande_pour_test(commande: &str) {
    memoriser_pour_session(&format!("cmd:{commande}"));
}

/// Confirmation à trois réponses : oui, non, ou toujours pour cette session pour la clé donnée.
fn confirmer_avec_session(titre: &str, detail: &str, cle: &str) -> bool {
    if autorise_pour_session(cle) {
        return true;
    }
    if crate::repl::dialogue::TUI_ACTIF.load(std::sync::atomic::Ordering::Relaxed) {
        let choix = [("Oui", 'o'), ("Toujours pour cette session", 't'), ("Non", 'n')];
        let reponse = crate::repl::dialogue::choisir(titre, detail, &choix);
        if reponse == Some(1) {
            memoriser_pour_session(cle);
        }
        return matches!(reponse, Some(0 | 1));
    }
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        return false;
    }
    let brut = crossterm::terminal::is_raw_mode_enabled().unwrap_or(false);
    if brut {
        let _ = crossterm::terminal::disable_raw_mode();
    }
    let choix = inquire::Select::new(
        &format!("{titre}\n  {detail}\n"),
        vec!["Oui", "Non", "Toujours pour cette session"],
    )
    .prompt();
    if brut {
        let _ = crossterm::terminal::enable_raw_mode();
    }
    match choix {
        Ok("Oui") => true,
        Ok("Toujours pour cette session") => {
            memoriser_pour_session(cle);
            true
        }
        _ => false,
    }
}

/// Demande à l’utilisateur de confirmer la commande. Sans terminal interactif, refus.
fn confirmer_commande(commande: &str) -> bool {
    confirmer_avec_session(
        "Exécuter cette commande dans le dossier courant ?",
        commande,
        &format!("cmd:{commande}"),
    )
}

/// Demande une confirmation explicite à l’utilisateur ; refus par défaut hors terminal.
pub(crate) fn confirmer(message: &str) -> bool {
    if crate::repl::dialogue::TUI_ACTIF.load(std::sync::atomic::Ordering::Relaxed) {
        let choix = [("Non", 'n'), ("Oui", 'o')];
        return crate::repl::dialogue::choisir("Confirmation", message, &choix) == Some(1);
    }
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        return false;
    }
    let brut = crossterm::terminal::is_raw_mode_enabled().unwrap_or(false);
    if brut {
        let _ = crossterm::terminal::disable_raw_mode();
    }
    let reponse = inquire::Confirm::new(message)
    .with_default(false)
    .prompt();
    if brut {
        let _ = crossterm::terminal::enable_raw_mode();
    }
    matches!(reponse, Ok(true))
}

/// Arrêt demandé par l’interface (Échap) : les commandes en cours sont arrêtées.
static INTERRUPTION: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn interrompre_commandes() {
    INTERRUPTION.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub fn reinitialiser_interruption() {
    INTERRUPTION.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// Nombre maximal de lignes diffusées en direct dans le TUI pendant un `cmd_run`.
const DIRECT_SORTIE_LIGNES_MAX: usize = 200;

/// Lance la commande via `sh -c` dans le dossier courant, avec délai et sortie bornée.
pub(crate) fn executer_commande(commande: &str) -> Result<Value> {
    executer_avec(commande, None, &INTERRUPTION)
}

/// Comme `executer_commande` ; chaque ligne de sortie est envoyée à `direct` dès qu’elle arrive.
pub(crate) fn executer_commande_avec_flux(
    commande: &str,
    direct: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) -> Result<Value> {
    executer_avec(commande, direct, &INTERRUPTION)
}

/// Exécute `cmd_run` en envoyant son encadré et ses lignes au fil de l’eau au TUI.
fn executer_commande_en_direct(
    commande: &str,
    progres: &tokio::sync::mpsc::UnboundedSender<Progres>,
) -> Result<Value> {
    let _ = progres.send(Progres::Ligne(format!("┌ sortie · {commande}")));
    let mut diffusees = 0usize;
    let resultat = executer_avec_rappel(
        commande,
        Some(&mut |ligne: &str| {
            if diffusees < DIRECT_SORTIE_LIGNES_MAX {
                let _ = progres.send(Progres::Ligne(format!("│ {ligne}")));
            } else if diffusees == DIRECT_SORTIE_LIGNES_MAX {
                let _ = progres.send(Progres::Ligne(format!(
                    "│ … affichage direct limité à {DIRECT_SORTIE_LIGNES_MAX} lignes"
                )));
            }
            diffusees += 1;
        }),
        &INTERRUPTION,
    );
    match &resultat {
        Ok(valeur) => {
            let code = valeur["code"].as_i64().unwrap_or(-1);
            let _ = progres.send(Progres::Ligne(format!("└ code {code}")));
        }
        Err(err) => {
            let _ = progres.send(Progres::Ligne(format!("└ {err}")));
        }
    }
    resultat
}

fn executer_avec(
    commande: &str,
    direct: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    interruption: &std::sync::atomic::AtomicBool,
) -> Result<Value> {
    match direct {
        Some(canal) => {
            let mut rappel = |ligne: &str| {
                let _ = canal.send(ligne.to_string());
            };
            executer_avec_rappel(commande, Some(&mut rappel), interruption)
        }
        None => executer_avec_rappel(commande, None, interruption),
    }
}

fn executer_avec_rappel(
    commande: &str,
    mut sur_ligne: Option<&mut dyn FnMut(&str)>,
    interruption: &std::sync::atomic::AtomicBool,
) -> Result<Value> {
    use std::io::{BufRead, BufReader, Read};
    use std::sync::atomic::Ordering;
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(commande)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Nouveau groupe de processus : l’interruption arrête sh et tous ses sous-processus.
        cmd.process_group(0);
    }
    let mut enfant = cmd
        .spawn()
        .with_context(|| format!("Impossible de lancer la commande : {commande}"))?;
    let (envoi, reception) = mpsc::channel::<String>();
    let mut flux: Vec<Box<dyn Read + Send>> = vec![];
    if let Some(sortie) = enfant.stdout.take() {
        flux.push(Box::new(sortie));
    }
    if let Some(erreurs) = enfant.stderr.take() {
        flux.push(Box::new(erreurs));
    }
    for lecteur in flux {
        let envoi = envoi.clone();
        std::thread::spawn(move || {
            let mut tampon = BufReader::new(lecteur);
            let mut ligne = Vec::new();
            while let Ok(octets) = tampon.read_until(b'\n', &mut ligne) {
                if octets == 0 {
                    break;
                }
                let texte = String::from_utf8_lossy(&ligne).trim_end_matches(['\n', '\r']).to_string();
                ligne.clear();
                if envoi.send(texte).is_err() {
                    break;
                }
            }
        });
    }
    drop(envoi);
    let debut = std::time::Instant::now();
    let mut texte = String::new();
    let statut = loop {
        while let Ok(ligne) = reception.try_recv() {
            transmettre(&mut texte, &mut sur_ligne, &ligne);
        }
        if let Some(statut) = enfant.try_wait()? {
            break statut;
        }
        if interruption.load(Ordering::Relaxed) {
            arreter(&mut enfant);
            bail!("Commande interrompue : {commande}");
        }
        if debut.elapsed() >= COMMANDE_DELAI {
            arreter(&mut enfant);
            bail!("Délai dépassé ({} s) pour la commande : {commande}", COMMANDE_DELAI.as_secs());
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    // Fin de sortie : les lecteurs peuvent encore avoir quelques lignes à rendre.
    while let Ok(ligne) = reception.recv_timeout(Duration::from_millis(300)) {
        transmettre(&mut texte, &mut sur_ligne, &ligne);
    }
    let total = texte.chars().count();
    let texte: String = if total > COMMANDE_SORTIE_MAX {
        texte.chars().skip(total - COMMANDE_SORTIE_MAX).collect()
    } else {
        texte
    };
    Ok(json!({
        "commande": commande,
        "code": statut.code().unwrap_or(-1),
        "sortie": texte,
        "tronque": total > COMMANDE_SORTIE_MAX,
    }))
}

fn transmettre(texte: &mut String, sur_ligne: &mut Option<&mut dyn FnMut(&str)>, ligne: &str) {
    if let Some(rappel) = sur_ligne.as_mut() {
        rappel(ligne);
    }
    texte.push_str(ligne);
    texte.push('\n');
}

fn arreter(enfant: &mut std::process::Child) {
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        const SIGKILL: i32 = 9;
        if let Ok(pid) = i32::try_from(enfant.id()) {
            if pid > 0 {
                // `process_group(0)` fait de sh le chef de groupe : `-pid` cible tout le groupe.
                unsafe {
                    let _ = kill(-pid, SIGKILL);
                }
            }
        }
    }
    let _ = enfant.kill();
    let _ = enfant.wait();
}

/// Fichiers parcourus par fs_grep / fs_glob / code_symboles : taille maximale, résultats et profondeur.
const GREP_TAILLE_MAX: u64 = 1_000_000;
const GREP_RESULTATS_MAX: usize = 100;
const GLOB_RESULTATS_MAX: usize = 200;
const SYMBOLES_MAX: usize = 200;
const GREP_PROFONDEUR_MAX: usize = 8;
const LIGNE_RESULTAT_MAX: usize = 200;
const USAGES_MAX_DEFINITIONS: usize = 60;
const USAGES_MAX_APPELS: usize = 120;

fn est_extension_source(ext: &str) -> bool {
    matches!(
        ext,
        "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "c" | "h" | "cpp" | "hpp" | "java" | "cs" | "rb" | "php"
    )
}

/// Ligne de commentaire pur (à ignorer par code_usages). En Rust, `#` introduit un attribut, pas un commentaire.
pub(crate) fn ligne_est_commentaire(ext: &str, ligne: &str) -> bool {
    let t = ligne.trim_start();
    if t.is_empty() || t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') {
        return true;
    }
    if t.starts_with('#') && !matches!(ext, "rs" | "c" | "h" | "cpp" | "hpp" | "cs") {
        return true;
    }
    if matches!(ext, "py" | "rb") && t.starts_with('#') {
        return true;
    }
    false
}

/// Vrai si `symbole` apparaît dans `ligne` comme mot entier (borné par des caractères
/// non alphanumériques et non `_`, donc « run » ne correspond pas à « cmd_run »).
pub(crate) fn est_occurrence_mot_entier(ligne: &str, symbole: &str) -> bool {
    if symbole.is_empty() {
        return false;
    }
    let mut debut = 0usize;
    while debut <= ligne.len() {
        let Some(pos) = ligne[debut..].find(symbole) else {
            return false;
        };
        let idx = debut + pos;
        let avant_ok = ligne[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        let apres = &ligne[idx + symbole.len()..];
        let apres_ok = apres
            .chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        if avant_ok && apres_ok {
            return true;
        }
        debut = idx + symbole.len();
        while debut < ligne.len() && !ligne.is_char_boundary(debut) {
            debut += 1;
        }
        if debut <= idx {
            debut = idx + 1;
        }
    }
    false
}

fn jetons_identifiants(ligne: &str) -> Vec<&str> {
    let mut jetons = vec![];
    let mut debut: Option<usize> = None;
    for (idx, c) in ligne.char_indices() {
        if c.is_alphanumeric() || c == '_' {
            if debut.is_none() {
                debut = Some(idx);
            }
        } else if let Some(d) = debut.take() {
            jetons.push(&ligne[d..idx]);
        }
    }
    if let Some(d) = debut {
        jetons.push(&ligne[d..]);
    }
    jetons
}

/// Vrai si `ligne` semble déclarer `symbole` (fn, struct, enum, trait, type, const, static, mod,
/// class, def, interface, func, impl…).
pub(crate) fn est_declaration_symbole(_ext: &str, ligne: &str, symbole: &str) -> bool {
    let jetons = jetons_identifiants(ligne);
    let mut i = 0usize;
    const MODIFICATEURS: [&str; 20] = [
        "pub", "crate", "super", "in", "export", "default", "declare", "async", "unsafe", "extern",
        "public", "private", "protected", "internal", "readonly", "abstract", "final", "sealed",
        "override", "virtual",
    ];
    const DECLARATIONS: [&str; 13] = [
        "fn", "struct", "enum", "trait", "type", "mod", "class", "def", "interface", "func",
        "namespace", "macro_rules", "record",
    ];
    while i < jetons.len() {
        let jeton = jetons[i];
        if jeton == "impl" {
            return jetons[i + 1..].iter().any(|t| *t == symbole);
        }
        if (jeton == "const" || jeton == "static") && i + 1 < jetons.len() {
            let suivant = jetons[i + 1];
            if DECLARATIONS.contains(&suivant) || suivant == "const" || suivant == "async" || suivant == "unsafe" || suivant == "fn" {
                i += 1;
                continue;
            }
            return suivant == symbole;
        }
        if DECLARATIONS.contains(&jeton) {
            return i + 1 < jetons.len() && jetons[i + 1] == symbole;
        }
        if MODIFICATEURS.contains(&jeton) {
            // Sauter aussi un éventuel ABI (« extern "C" » dont « C » devient un jeton).
            i += 1;
            if jeton == "extern" && i < jetons.len() && !DECLARATIONS.contains(&jetons[i]) && jetons[i] != "fn" {
                let suivant = jetons[i];
                if suivant != symbole && !MODIFICATEURS.contains(&suivant) {
                    i += 1;
                }
            }
            continue;
        }
        return false;
    }
    false
}

/// Vérifie si `chemin_relatif` (séparateur `/`) correspond au motif glob (`**`, `*`, `?`).
pub(crate) fn correspond_glob(motif: &str, chemin_relatif: &str) -> bool {
    let motif = motif.trim().trim_start_matches("./");
    let chemin = chemin_relatif.trim_start_matches("./");
    if !motif.contains('/') {
        let nom = chemin.rsplit('/').next().unwrap_or(chemin);
        return glob_segment(motif, nom) || glob_segments(&["**", motif], &chemin.split('/').collect::<Vec<_>>());
    }
    let m_segs: Vec<&str> = motif.split('/').filter(|s| !s.is_empty()).collect();
    let c_segs: Vec<&str> = chemin.split('/').filter(|s| !s.is_empty()).collect();
    glob_segments(&m_segs, &c_segs)
}

fn glob_segments(motif: &[&str], chemin: &[&str]) -> bool {
    if motif.is_empty() {
        return chemin.is_empty();
    }
    if motif[0] == "**" {
        return glob_segments(&motif[1..], chemin)
            || (!chemin.is_empty() && glob_segments(motif, &chemin[1..]));
    }
    !chemin.is_empty() && glob_segment(motif[0], chemin[0]) && glob_segments(&motif[1..], &chemin[1..])
}

fn glob_segment(motif: &str, texte: &str) -> bool {
    let m: Vec<char> = motif.chars().collect();
    let t: Vec<char> = texte.chars().collect();
    let (mut mi, mut ti) = (0usize, 0usize);
    let (mut etoile_m, mut etoile_t) = (None, 0usize);
    while ti < t.len() {
        if mi < m.len() && (m[mi] == '?' || m[mi] == t[ti]) {
            mi += 1;
            ti += 1;
        } else if mi < m.len() && m[mi] == '*' {
            etoile_m = Some(mi);
            mi += 1;
            etoile_t = ti;
        } else if let Some(sm) = etoile_m {
            mi = sm + 1;
            etoile_t += 1;
            ti = etoile_t;
        } else {
            return false;
        }
    }
    while mi < m.len() && m[mi] == '*' {
        mi += 1;
    }
    mi == m.len()
}

/// Extrait une signature de symbole de haut niveau si `ligne` en déclare un.
fn extraire_symbole_ligne(ext: &str, ligne: &str) -> Option<String> {
    let brut = ligne.trim_end();
    let indent = brut.chars().take_while(|c| *c == ' ' || *c == '\t').count();
    let t = brut.trim_start();
    if t.is_empty() || t.starts_with("//") || t.starts_with('#') || t.starts_with("/*") || t.starts_with('*') {
        return None;
    }
    let retenu = match ext {
        "rs" if indent <= 4 => {
            let mut reste = t;
            for modificateur in [
                "pub(crate) ",
                "pub(super) ",
                "pub ",
                "default ",
                "async ",
                "unsafe ",
                "const ",
            ] {
                if let Some(apres) = reste.strip_prefix(modificateur) {
                    reste = apres.trim_start();
                }
            }
            if let Some(apres) = reste.strip_prefix("extern ") {
                let apres = apres.trim_start();
                if apres.starts_with('"') {
                    if let Some(fin_abi) = apres[1..].find('"') {
                        reste = apres[fin_abi + 2..].trim_start();
                    }
                } else {
                    reste = apres;
                }
            }
            reste.starts_with("fn ")
                || reste.starts_with("struct ")
                || reste.starts_with("enum ")
                || reste.starts_with("trait ")
                || reste.starts_with("impl ")
                || reste.starts_with("impl<")
                || reste.starts_with("mod ")
                || reste.starts_with("type ")
                || (indent == 0 && (t.starts_with("const ") || t.starts_with("pub const ") || t.starts_with("static ") || t.starts_with("pub static ") || t.starts_with("macro_rules! ")))
        }
        "py" if indent <= 4 => {
            t.starts_with("def ") || t.starts_with("async def ") || t.starts_with("class ")
        }
        "ts" | "tsx" | "js" | "jsx" if indent <= 2 => {
            let mut reste = t;
            for m in ["export ", "default ", "declare ", "async "] {
                if let Some(apres) = reste.strip_prefix(m) {
                    reste = apres.trim_start();
                }
            }
            reste.starts_with("function ")
                || reste.starts_with("class ")
                || reste.starts_with("interface ")
                || reste.starts_with("type ")
                || reste.starts_with("enum ")
        }
        "go" | "c" | "h" | "cpp" | "hpp" if indent == 0 => {
            t.starts_with("func ")
                || t.starts_with("type ")
                || t.starts_with("struct ")
                || t.starts_with("class ")
                || t.starts_with("enum ")
                || t.starts_with("namespace ")
        }
        _ => false,
    };
    if !retenu {
        return None;
    }
    let propre = t.trim_end_matches('{').trim_end();
    let signature: String = propre.chars().take(140).collect();
    let prefixe = if indent > 0 { "  " } else { "" };
    Some(format!("{prefixe}{signature}"))
}
/// Lignes renvoyées par fs_read avec debut/fin : 200 par défaut, 400 au plus.
const LIGNES_PAR_LECTURE: usize = 200;
const LIGNES_LECTURE_MAX: usize = 400;

/// Lecture par plage de lignes, numérotées « N: texte » pour pouvoir les citer.
fn lire_lignes(path: &str, contenu: &str, debut: Option<u64>, fin: Option<u64>) -> Result<Value> {
    let lignes: Vec<&str> = contenu.lines().collect();
    let total = lignes.len();
    let debut = debut.unwrap_or(1);
    if debut == 0 {
        bail!("debut doit valoir 1 ou plus (numéros de lignes à partir de 1)");
    }
    let debut = debut as usize;
    if debut > total {
        return Ok(json!({
            "path": path,
            "content": "",
            "lignes_total": total,
            "avertissement": format!("Le fichier ne compte que {total} lignes."),
        }));
    }
    let fin_demandee = fin.map(|f| f as usize).unwrap_or(debut + LIGNES_PAR_LECTURE - 1);
    if fin_demandee < debut {
        bail!("fin ({fin_demandee}) doit être supérieure ou égale à debut ({debut})");
    }
    let fin = fin_demandee.min(total).min(debut + LIGNES_LECTURE_MAX - 1);
    let texte = lignes[debut - 1..fin]
        .iter()
        .enumerate()
        .map(|(i, ligne)| format!("{}: {ligne}", debut + i))
        .collect::<Vec<_>>()
        .join("
");
    let mut sortie = json!({
        "path": path,
        "content": texte,
        "lignes": format!("{debut}-{fin}"),
        "lignes_total": total,
    });
    if fin < fin_demandee.min(total) {
        sortie["avertissement"] = json!(format!(
            "Lecture limitée à {LIGNES_LECTURE_MAX} lignes : demandez la suite à partir de la ligne {}.",
            fin + 1
        ));
    }
    Ok(sortie)
}

fn trouver_positions(hay: &[&str], needle: &[&str]) -> Vec<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return vec![];
    }
    (0..=hay.len() - needle.len())
        .filter(|&i| hay[i..i + needle.len()] == *needle)
        .collect()
}

fn indentation_commune(lignes: &[&str]) -> usize {
    lignes
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.chars().take_while(|c| *c == ' ' || *c == '\t').count())
        .min()
        .unwrap_or(0)
}

fn lignes_sans_indentation(lignes: &[&str]) -> Vec<String> {
    let min = indentation_commune(lignes);
    lignes
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                String::new()
            } else {
                l.chars().skip(min).collect::<String>().trim_end().to_string()
            }
        })
        .collect()
}

fn reconstruire_lignes(lignes: &[String], eol: &str, termine_par_nl: bool) -> String {
    let mut texte = lignes.join(eol);
    if termine_par_nl {
        texte.push_str(eol);
    }
    texte
}

/// Extrait numéroté de ±5 lignes autour de la ligne du fichier la plus proche de `old`.
fn extrait_le_plus_proche(contenu: &str, old: &str) -> Option<(usize, usize, String)> {
    let lignes: Vec<&str> = contenu.lines().collect();
    if lignes.is_empty() {
        return None;
    }
    let premier = old.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let jetons = |texte: &str| -> Vec<String> {
        texte
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|t| t.chars().count() >= 2)
            .map(|t| t.to_lowercase())
            .collect()
    };
    let cible = jetons(premier);
    let mut meilleur = 0usize;
    let mut meilleur_score = 0usize;
    for (idx, ligne) in lignes.iter().enumerate() {
        if cible.is_empty() {
            break;
        }
        let mots = jetons(ligne);
        let score = cible.iter().filter(|t| mots.iter().any(|m| m == *t)).count();
        if score > meilleur_score {
            meilleur_score = score;
            meilleur = idx;
        }
    }
    let debut = meilleur.saturating_sub(5);
    let fin = (meilleur + 6).min(lignes.len());
    let extrait = (debut..fin)
        .map(|i| format!("  {}: {}", i + 1, lignes[i]))
        .collect::<Vec<_>>()
        .join("\n");
    Some((debut + 1, fin, extrait))
}

/// Remplacement tolérant : exact, puis fins de ligne ignorées, puis indentation relative.
/// En cas d’échec, le message inclut l’extrait du fichier le plus proche (numéroté) pour
/// permettre au modèle de corriger en un seul tour. Refuse toujours toute ambiguïté sans `toutes`.
fn remplacer_intelligent(
    contenu: &str,
    old: &str,
    new: &str,
    toutes: bool,
    path: &str,
    prefixe_err: &str,
) -> Result<(String, usize, &'static str)> {
    if old.is_empty() {
        bail!("{prefixe_err}'old' ne peut pas être vide");
    }
    // Passe 1 : correspondance exacte (avec normalisation CRLF transparente).
    let mut cible_old = old.to_string();
    let mut cible_new = new.to_string();
    let mut count = contenu.matches(&cible_old).count();
    let mut methode = "exacte";
    if count == 0 && old.contains('\n') && !old.contains("\r\n") && contenu.contains("\r\n") {
        let old_crlf = old.replace('\n', "\r\n");
        let new_crlf = new.replace('\n', "\r\n");
        let c = contenu.matches(&old_crlf).count();
        if c > 0 {
            cible_old = old_crlf;
            cible_new = new_crlf;
            count = c;
            methode = "exacte-crlf";
        }
    }
    if count > 0 {
        if count > 1 && !toutes {
            bail!(
                "{prefixe_err}le texte apparaît {count} fois dans '{path}' : ajoutez des lignes autour pour le rendre unique, ou passez toutes=true pour remplacer chaque occurrence."
            );
        }
        return Ok((contenu.replace(&cible_old, &cible_new), count, methode));
    }

    let eol = if contenu.contains("\r\n") { "\r\n" } else { "\n" };
    // La reconstruction ligne par ligne ne doit jamais modifier silencieusement
    // les séparateurs présents ailleurs dans un fichier aux fins de ligne mixtes.
    let fins_mixtes = contenu.contains("\r\n") && contenu.replace("\r\n", "").contains('\n');
    let termine_par_nl = contenu.ends_with('\n');
    let lignes_contenu: Vec<&str> = contenu.lines().collect();
    let lignes_old: Vec<&str> = old.lines().collect();
    let nouvelles: Vec<String> = new.lines().map(str::to_string).collect();

    // Passe 2 : espaces de fin de ligne ignorées.
    if !lignes_old.is_empty() {
        let old_norm: Vec<&str> = lignes_old.iter().map(|l| l.trim_end()).collect();
        let contenu_norm: Vec<&str> = lignes_contenu.iter().map(|l| l.trim_end()).collect();
        let positions = trouver_positions(&contenu_norm, &old_norm);
        if !positions.is_empty() {
            if fins_mixtes {
                bail!("{prefixe_err}fins de ligne mixtes dans '{path}' : remplacement approximatif refusé ; fournissez le texte exact.");
            }
            if positions.windows(2).any(|p| p[1] < p[0] + old_norm.len()) {
                bail!("{prefixe_err}correspondances chevauchantes dans '{path}' : remplacement refusé.");
            }
            if positions.len() > 1 && !toutes {
                bail!(
                    "{prefixe_err}le texte apparaît {} fois dans '{path}' (fins de ligne ignorées) : ajoutez des lignes autour pour le rendre unique, ou passez toutes=true pour remplacer chaque occurrence.",
                    positions.len()
                );
            }
            let mut lignes: Vec<String> = lignes_contenu.iter().map(|s| s.to_string()).collect();
            for position in positions.iter().rev() {
                lignes.splice(*position..*position + old_norm.len(), nouvelles.iter().cloned());
            }
            let updated = reconstruire_lignes(&lignes, eol, termine_par_nl);
            return Ok((updated, positions.len(), "espaces-fin"));
        }
    }

    // Passe 3 : indentation relative tolérante (unique uniquement, ou toutes=true).
    let eligible = lignes_old.len() >= 2 || old.trim().chars().count() >= 12;
    if eligible && !lignes_old.is_empty() && lignes_old.len() <= lignes_contenu.len() {
        let old_normalise = lignes_sans_indentation(&lignes_old);
        let mut positions = vec![];
        for debut in 0..=lignes_contenu.len() - lignes_old.len() {
            let fenetre = &lignes_contenu[debut..debut + lignes_old.len()];
            if lignes_sans_indentation(fenetre) == old_normalise {
                positions.push(debut);
            }
        }
        if !positions.is_empty() {
            if fins_mixtes {
                bail!("{prefixe_err}fins de ligne mixtes dans '{path}' : remplacement approximatif refusé ; fournissez le texte exact.");
            }
            if positions.windows(2).any(|p| p[1] < p[0] + lignes_old.len()) {
                bail!("{prefixe_err}correspondances chevauchantes dans '{path}' : remplacement refusé.");
            }
            let indentation_avec_tabulation = |l: &str| {
                l.chars().take_while(|c| *c == ' ' || *c == '\t').any(|c| c == '\t')
            };
            if lignes_old.iter().any(|l| indentation_avec_tabulation(l))
                || nouvelles.iter().any(|l| indentation_avec_tabulation(l))
                || positions.iter().any(|p| lignes_contenu[*p..*p + lignes_old.len()]
                    .iter().any(|l| indentation_avec_tabulation(l)))
            {
                bail!("{prefixe_err}indentation avec tabulations dans '{path}' : remplacement approximatif refusé ; fournissez le texte exact.");
            }
            if positions.len() > 1 && !toutes {
                bail!(
                    "{prefixe_err}le texte apparaît {} fois dans '{path}' (indentation relative) : ajoutez des lignes autour pour le rendre unique, ou passez toutes=true pour remplacer chaque occurrence.",
                    positions.len()
                );
            }
            let old_base = indentation_commune(&lignes_old) as isize;
            let mut lignes: Vec<String> = lignes_contenu.iter().map(|s| s.to_string()).collect();
            for position in positions.iter().rev() {
                let fenetre = &lignes_contenu[*position..*position + lignes_old.len()];
                let reel_base = indentation_commune(fenetre) as isize;
                let delta = reel_base - old_base;
                let indent_ajustee: Vec<String> = nouvelles
                    .iter()
                    .map(|l| {
                        if l.trim().is_empty() {
                            String::new()
                        } else {
                            let actuelle = l
                                .chars()
                                .take_while(|c| *c == ' ' || *c == '\t')
                                .count() as isize;
                            let cible = (actuelle + delta).max(0) as usize;
                            format!("{}{}", " ".repeat(cible), l.trim_start())
                        }
                    })
                    .collect();
                lignes.splice(*position..*position + lignes_old.len(), indent_ajustee);
            }
            let updated = reconstruire_lignes(&lignes, eol, termine_par_nl);
            return Ok((updated, positions.len(), "indentation"));
        }
    }

    // Introuvable : fournir l’extrait le plus proche, numéroté, pour corriger en un tour.
    if let Some((debut, fin, extrait)) = extrait_le_plus_proche(contenu, old) {
        bail!(
            "{prefixe_err}texte à remplacer introuvable dans '{path}'. Extrait le plus proche (lignes {debut}-{fin}) :\n{extrait}\nAjustez 'old' d’après ces lignes (indentation et contenu exacts)."
        );
    }
    bail!("{prefixe_err}texte à remplacer introuvable dans '{path}' (fichier vide).");
}

/// Liste jusqu’à `limite` chemins relatifs du dossier `racine` (sans dossiers générés ni cachés), pour l’autocomplétion `@`.
pub(crate) fn lister_fichiers_projet(racine: &Path, limite: usize) -> Vec<String> {
    let mut fichiers = vec![];
    parcourir_fichiers(racine, 0, &mut |fichier| {
        let rel = fichier
            .strip_prefix(racine)
            .unwrap_or(fichier)
            .to_string_lossy()
            .replace('\\', "/");
        if !rel.is_empty() {
            fichiers.push(rel);
        }
        fichiers.len() < limite
    });
    fichiers
}

/// Parcours récursif des fichiers d’un dossier, sans les dossiers générés ni cachés.
/// `visite` renvoie faux pour arrêter ; la fonction renvoie faux si elle a été arrêtée.
fn parcourir_fichiers(chemin: &Path, profondeur: usize, visite: &mut dyn FnMut(&Path) -> bool) -> bool {
    if chemin.is_file() {
        return visite(chemin);
    }
    let Ok(lecture) = fs::read_dir(chemin) else {
        return true;
    };
    let mut entrees: Vec<PathBuf> = lecture.flatten().map(|entree| entree.path()).collect();
    entrees.sort();
    for entree in entrees {
        let nom = entree.file_name().map(|nom| nom.to_string_lossy().into_owned()).unwrap_or_default();
        if nom.starts_with('.') || DOSSIERS_IGNORES_LISTING.contains(&nom.as_str()) {
            continue;
        }
        let continuer = if entree.is_dir() {
            profondeur >= GREP_PROFONDEUR_MAX || parcourir_fichiers(&entree, profondeur + 1, visite)
        } else {
            !entree.is_file() || visite(&entree)
        };
        if !continuer {
            return false;
        }
    }
    true
}

/// Limites de lecture et de listing, pour garder les réponses d’outils raisonnables.
const LECTURE_MAX_CARACTERES: usize = 100_000;
const LISTE_MAX_ENTREES: usize = 300;
const LISTE_PROFONDEUR_MAX: usize = 6;
const DOSSIERS_IGNORES_LISTING: [&str; 8] =
    [".git", "target", "node_modules", ".venv", "venv", "__pycache__", "dist", ".ua"];

/// Liste les entrées d’un dossier, en récursif si demandé, en ignorant les dossiers
/// générés et cachés. S’arrête proprement à `LISTE_MAX_ENTREES`.
fn lister_dossier(
    dossier: &Path,
    prefixe: &str,
    recursif: bool,
    profondeur: usize,
    entries: &mut Vec<String>,
    tronque: &mut bool,
) -> std::io::Result<()> {
    for entry in fs::read_dir(dossier)?.flatten() {
        if entries.len() >= LISTE_MAX_ENTREES {
            *tronque = true;
            return Ok(());
        }
        let nom = entry.file_name().to_string_lossy().to_string();
        if nom.starts_with('.') || DOSSIERS_IGNORES_LISTING.contains(&nom.as_str()) {
            continue;
        }
        let chemin = entry.path();
        let relatif = format!("{prefixe}{nom}");
        if chemin.is_dir() {
            entries.push(format!("{relatif}/"));
            if recursif && profondeur < LISTE_PROFONDEUR_MAX {
                lister_dossier(&chemin, &format!("{relatif}/"), recursif, profondeur + 1, entries, tronque)?;
            }
        } else {
            entries.push(relatif);
        }
    }
    Ok(())
}

fn tool_is_write(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "write", "create", "mkdir", "edit", "move", "copy", "delete", "remove", "touch",
        "append", "save", "rename", "_rm", "_mv", "_cp",
    ]
    .iter()
    .any(|kw| name.contains(kw))
}

fn collect_tool_paths(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, val) in map {
                let key_lower = key.to_ascii_lowercase();
                let is_path_key = key_lower.contains("path")
                    || matches!(
                        key_lower.as_str(),
                        "file" | "filename" | "dir" | "directory" | "destination" | "dest"
                            | "target"
                    );
                if is_path_key {
                    match val {
                        Value::String(s) => out.push(s.clone()),
                        Value::Array(items) => {
                            for item in items {
                                if let Some(s) = item.as_str() {
                                    out.push(s.to_string());
                                }
                            }
                        }
                        _ => {}
                    }
                } else {
                    collect_tool_paths(val, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_tool_paths(item, out);
            }
        }
        _ => {}
    }
}

/// Les outils MCP peuvent agir hors du dépôt : ils ne sont autorisés qu’au niveau `rwx-`.
fn mcp_autorise(niveau: &str, nom: &str) -> Result<()> {
    if niveau == "rwx-" {
        return Ok(());
    }
    bail!("Outil MCP refusé : niveau .perm {niveau} (rwx- requis) pour {nom}")
}

fn check_tool_perm(config: &GlobalConfig, tool_name: &str, args: &Value) -> Result<()> {
    let cfg = config.read();
    if cfg.perm_level() == "rwx-" {
        return Ok(());
    }
    let mut paths = vec![];
    collect_tool_paths(args, &mut paths);
    let write = tool_is_write(tool_name);
    for path in &paths {
        if path.is_empty() {
            continue;
        }
        if write {
            cfg.perm_guard_write(Path::new(path))?;
        } else {
            cfg.perm_guard_read(Path::new(path))?;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn polyfill_cmd_name<T: AsRef<Path>>(cmd_name: &str, bin_dir: &[T]) -> String {
    let cmd_name = cmd_name.to_string();
    if let Ok(exts) = std::env::var("PATHEXT") {
        for name in exts.split(';').map(|ext| format!("{cmd_name}{ext}")) {
            for dir in bin_dir {
                let path = dir.as_ref().join(&name);
                if path.exists() {
                    return name.to_string();
                }
            }
        }
    }
    cmd_name
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::RwLock;
    use std::sync::Arc;

    fn test_config(level: &str) -> GlobalConfig {
        let mut cfg = Config::default();
        cfg.perm_level = level.to_string();
        Arc::new(RwLock::new(cfg))
    }

    #[test]
    fn fs_list_recursive_skips_generated_dirs_and_fs_read_flags_truncation() {
        let cfg = test_config("rwx-");
        let dir = std::env::temp_dir().join(format!("aichat-list-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.join("target/ignore.rs"), "").unwrap();
        let chemin = dir.to_string_lossy().to_string();

        let call = ToolCall::new("fs_list".into(), json!({"path": chemin, "recursif": false}), None);
        let out = call.eval(&cfg).unwrap();
        let entrees: Vec<String> = out["entries"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        assert_eq!(entrees, vec!["src/".to_string()]);

        let call = ToolCall::new("fs_list".into(), json!({"path": chemin}), None);
        let out = call.eval(&cfg).unwrap();
        let entrees: Vec<String> = out["entries"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        assert!(entrees.contains(&"src/main.rs".to_string()));
        assert!(!entrees.iter().any(|e| e.contains("target")));

        // fs_read sur un répertoire renvoie son arborescence récursive au lieu d'échouer.
        let dir_read = ToolCall::new("fs_read".into(), json!({"path": chemin}), None)
            .eval(&cfg)
            .unwrap();
        assert_eq!(dir_read["est_repertoire"], true);
        assert!(dir_read["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("src/main.rs")));

        let fichier = dir.join("long.txt");
        std::fs::write(&fichier, "a".repeat(LECTURE_MAX_CARACTERES + 5)).unwrap();
        let call = ToolCall::new("fs_read".into(), json!({"path": fichier.to_string_lossy()}), None);
        let out = call.eval(&cfg).unwrap();
        assert_eq!(out["tronque"], true);
        assert!(out["avertissement"].as_str().unwrap().contains("tronqué"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn executer_commande_returns_exit_code_and_output() {
        let out = executer_commande("echo bonjour; echo erreur 1>&2; exit 3").unwrap();
        assert_eq!(out["code"], 3);
        let sortie = out["sortie"].as_str().unwrap();
        assert!(sortie.contains("bonjour"));
        assert!(sortie.contains("erreur"));
    }

    #[test]
    fn cmd_run_is_refused_without_full_permission_and_without_confirmation() {
        let lecture = test_config("rw-");
        let call = ToolCall::new("cmd_run".into(), json!({"commande": "echo bonjour"}), None);
        let erreur = call.eval(&lecture).unwrap_err().to_string();
        assert!(erreur.contains("rwx-"), "{erreur}");

        // En test, stdin n’est pas un terminal : la confirmation est refusée.
        let cfg = test_config("rwx-");
        let call = ToolCall::new("cmd_run".into(), json!({"commande": "echo bonjour"}), None);
        let erreur = call.eval(&cfg).unwrap_err().to_string();
        assert!(erreur.contains("refusée par l’utilisateur"), "{erreur}");
    }

    #[test]
    fn missing_file_error_is_returned_to_the_model() {
        let cfg = test_config("rwx-");
        let file = std::env::temp_dir().join(format!("aichat-absent-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let call = ToolCall::new(
            "fs_read".into(),
            json!({"path": file.to_string_lossy()}),
            None,
        );
        let results = eval_tool_calls(&cfg, vec![call]).unwrap();
        assert_eq!(results.len(), 1);
        let erreur = results[0].output["error"].as_str().unwrap_or_default();
        assert!(erreur.contains("Impossible de lire"), "{erreur}");
        assert_eq!(results[0].output["outil"], "fs_read");
        assert!(results[0].output["piste"]
            .as_str()
            .unwrap_or_default()
            .contains("chemin"));
    }

    #[test]
    fn builtin_fs_tools_roundtrip() {
        let cfg = test_config("rwx-");
        let dir = std::env::temp_dir().join(format!("aichat-fs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("code.rs");
        let path = file.to_string_lossy().to_string();

        let call = ToolCall::new("fs_write".into(), json!({"path": path, "content": "fn a() {}"}), None);
        let out = call.eval(&cfg).unwrap();
        assert_eq!(out["written"], 9);

        let call = ToolCall::new("fs_read".into(), json!({"path": path}), None);
        let out = call.eval(&cfg).unwrap();
        assert_eq!(out["content"], "fn a() {}");

        let call = ToolCall::new(
            "fs_edit".into(),
            json!({"path": path, "old": "a()", "new": "b()"}),
            None,
        );
        let out = call.eval(&cfg).unwrap();
        assert_eq!(out["replacements"], 1);

        let call = ToolCall::new(
            "fs_list".into(),
            json!({"path": dir.to_string_lossy().to_string()}),
            None,
        );
        let out = call.eval(&cfg).unwrap();
        assert_eq!(out["entries"], json!(["code.rs"]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn perm_rw_blocks_write_outside_cwd() {
        let cfg = test_config("rw-");
        // Écriture hors répertoire courant : refusée.
        let args = json!({"path": "/etc/ecriture-interdite.rs", "content": "fn main() {}"});
        assert!(check_tool_perm(&cfg, "fs_write", &args).is_err());
        // Écriture dans le répertoire courant : autorisée.
        let args = json!({"path": "src/code_genere.rs", "content": "fn main() {}"});
        assert!(check_tool_perm(&cfg, "fs_write", &args).is_ok());
        // En lecture seule, même le répertoire courant refuse l’écriture.
        let cfg = test_config("r--");
        assert!(check_tool_perm(&cfg, "fs_write", &args).is_err());
        // Lecture d’un projet/fichier ordinaire : autorisée en r-- et rw-.
        let args = json!({"path": "/etc/hostname"});
        assert!(check_tool_perm(&cfg, "fs_read", &args).is_ok());
        // Lecture d’un secret sensible (.ssh, /etc/shadow) hors rwx- : refusée.
        let args_secret = json!({"path": "/home/test/.ssh/id_rsa"});
        assert!(check_tool_perm(&cfg, "fs_read", &args_secret).is_err());
        // Accès complet : tout est autorisé.
        let cfg = test_config("rwx-");
        let args = json!({"path": "/etc/ecriture-interdite.rs", "content": "x"});
        assert!(check_tool_perm(&cfg, "fs_write", &args).is_ok());
    }
}

#[cfg(test)]
mod tests_mcp_perm {
    use super::*;

    #[test]
    fn outil_mcp_refuse_hors_rwx() {
        assert!(mcp_autorise("rwx-", "outil").is_ok());
        assert!(mcp_autorise("rw-", "outil").is_err());
        assert!(mcp_autorise("r--", "outil").is_err());
    }
}

#[cfg(test)]
mod tests_autorisation_session {
    use super::*;

    #[test]
    fn autorisation_pour_session_par_cle_exacte() {
        assert!(!autorise_pour_session("cmd:cargo test-unique"));
        memoriser_pour_session("cmd:cargo test-unique");
        assert!(autorise_pour_session("cmd:cargo test-unique"));
        assert!(!autorise_pour_session("cmd:cargo test-unique --all"));
        assert!(confirmer_avec_session("?", "", "cmd:cargo test-unique"));
    }
}

#[cfg(test)]
mod tests_outils_lecture {
    use super::*;

    #[tokio::test]
    async fn sous_agent_refuse_agents_non_autorises_et_outils_dangereux() {
        let noms: Vec<String> = declarations_sous_agent().into_iter().map(|d| d.name).collect();
        assert!(noms.contains(&"fs_read".to_string()));
        for interdit in ["cmd_run", "fs_write", "fs_edit", "sous_agent", "memoire_projet"] {
            assert!(!noms.contains(&interdit.to_string()));
        }
        let erreur = executer_sous_agent(
            &config_rwx(), &json!({"agent":"code", "mission":"modifier"}), None,
            create_abort_signal()
        ).await.unwrap_err();
        assert!(erreur.to_string().contains("analyst et plan"));
        let config = config_rwx();
        config.write().function_calling = false;
        let appel = ToolCall::new("sous_agent".into(), json!({"agent":"analyst", "mission":"lire"}), None);
        let resultat = eval_tool_calls_async(&config, vec![appel], create_abort_signal()).await.unwrap();
        assert!(resultat[0].output["error"].as_str().unwrap().contains("non autorisé"));
        let interruption = create_abort_signal();
        interruption.set_ctrlc();
        let appel = ToolCall::new("fs_write".into(), json!({"path":"ne-pas-creer", "content":"x"}), None);
        assert!(eval_tool_calls_async(&config, vec![appel], interruption).await.is_err());
    }

    #[tokio::test]
    async fn sous_agent_lit_sans_ecrire_et_conserve_la_session() {
        assert!(std::env::var_os("FAUX_API_BASE").is_none(), "FAUX_API_BASE doit être absente pour ce test local");
        assert!(std::env::var_os("FAUX_API_KEY").is_none(), "FAUX_API_KEY doit être absente pour ce test local");
        let dossier = dossier_test("sous-agent-faux");
        let source = dossier.join("source.txt");
        let cible = dossier.join("interdit.txt");
        fs::write(&source, "contenu synthetique").unwrap();
        let modele = crate::test_support::FauxModele::demarrer(vec![
            crate::test_support::reponse_outils(vec![
                ("lecture", "fs_read", json!({"path": source})),
                ("ecriture", "fs_write", json!({"path": cible, "content":"interdit"})),
            ]),
            crate::test_support::reponse_texte("Synthèse synthétique."),
        ]).await;
        let yaml = format!(
            "model: faux:codeur\nfunction_calling: true\nperm_level: rwx-\nsave: false\nsave_session: false\nclients:\n  - type: openai-compatible\n    name: faux\n    api_base: http://127.0.0.1:{}/v1\n    models:\n      - name: codeur\n        supports_function_calling: true\n        max_input_tokens: 32000\n",
            modele.port
        );
        let mut cfg: Config = serde_yaml::from_str(&yaml).unwrap();
        cfg.setup_model().unwrap();
        let parent = Agent::integre_pour_test(&cfg, "code").unwrap();
        cfg.creer_session_temporaire_pour_test();
        cfg.agent = Some(parent);
        let analyst = Agent::integre_pour_test(&cfg, "analyst").unwrap();
        let mut role = crate::config::Role::new("analyst", "Consigne synthétique.");
        role.sync(&analyst);
        let config: GlobalConfig = Arc::new(RwLock::new(cfg));
        let avant = format!("{:?}", config.read().session);
        let entree = Input::from_str(&config, "mission isolée", Some(role));
        let resultat = executer_sous_agent_avec_input(
            &config, "analyst", "mission isolée", entree, &dossier, None, create_abort_signal()
        ).await.unwrap();
        assert_eq!(resultat["synthese"], "Synthèse synthétique.");
        assert!(!cible.exists(), "le sous-agent ne doit pas écrire");
        let requetes = modele.requetes.lock();
        assert_eq!(requetes.len(), 2);
        let outils = requetes[0]["tools"].as_array().unwrap();
        assert!(outils.iter().any(|o| o["function"]["name"] == "fs_read"));
        assert!(!outils.iter().any(|o| o["function"]["name"] == "fs_write"));
        let seconde = requetes[1].to_string();
        assert!(seconde.contains("contenu synthetique"));
        assert!(seconde.contains("Outil interdit au sous-agent"));
        let apres = format!("{:?}", config.read().session);
        assert_eq!(avant, apres);
        assert!(config.read().last_message.is_none());
        drop(requetes);
        crate::citations::effacer_rapport_test(&dossier);
        let _ = fs::remove_dir_all(&dossier);
    }
    use parking_lot::RwLock;
    use std::sync::Arc;

    fn config_rwx() -> GlobalConfig {
        let mut cfg = Config::default();
        cfg.perm_level = "rwx-".to_string();
        Arc::new(RwLock::new(cfg))
    }

    fn dossier_test(nom: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aichat-{nom}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fs_read_par_plage_numerote_les_lignes() {
        let dir = dossier_test("plage");
        let fichier = dir.join("a.txt");
        fs::write(&fichier, "un\ndeux\ntrois\nquatre").unwrap();
        let out = ToolCall::new("fs_read".into(), json!({"path": fichier, "debut": 2, "fin": 3}), None)
            .eval(&config_rwx())
            .unwrap();
        assert_eq!(out["content"], "2: deux\n3: trois");
        assert_eq!(out["lignes"], "2-3");
        assert_eq!(out["lignes_total"], 4);
        let fin = ToolCall::new("fs_read".into(), json!({"path": fichier, "debut": 9}), None).eval(&config_rwx()).unwrap();
        assert!(fin["avertissement"].as_str().unwrap().contains("4 lignes"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fs_grep_trouve_fichier_et_ligne_en_ignorant_les_generes() {
        let dir = dossier_test("grep");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("target")).unwrap();
        fs::write(dir.join("src/lib.rs"), "fn a() {}\nlet Somme = 1;\n").unwrap();
        fs::write(dir.join("target/caché.rs"), "somme").unwrap();
        let out = ToolCall::new(
            "fs_grep".into(),
            json!({"motif": "somme", "path": dir, "insensible": true}),
            None,
        )
        .eval(&config_rwx())
        .unwrap();
        let resultats = out["resultats"].as_array().unwrap();
        assert_eq!(resultats.len(), 1, "{out}");
        assert!(resultats[0].as_str().unwrap().ends_with("src/lib.rs:2: let Somme = 1;"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fs_edit_refuse_une_occurrence_multiple_sans_toutes() {
        let dir = dossier_test("edit");
        let fichier = dir.join("a.txt");
        fs::write(&fichier, "x\nx\n").unwrap();
        let erreur = ToolCall::new("fs_edit".into(), json!({"path": fichier, "old": "x", "new": "y"}), None)
            .eval(&config_rwx())
            .unwrap_err()
            .to_string();
        assert!(erreur.contains("2 fois"), "{erreur}");
        assert_eq!(fs::read_to_string(&fichier).unwrap(), "x\nx\n");
        ToolCall::new("fs_edit".into(), json!({"path": fichier, "old": "x", "new": "y", "toutes": true}), None)
            .eval(&config_rwx())
            .unwrap();
        assert_eq!(fs::read_to_string(&fichier).unwrap(), "y\ny\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_lire_refuse_les_options_deguisees() {
        let erreur = ToolCall::new("git_lire".into(), json!({"action": "diff", "revision": "--output=/tmp/x"}), None)
            .eval(&config_rwx())
            .unwrap_err()
            .to_string();
        assert!(erreur.contains("refusée"), "{erreur}");
        let erreur = ToolCall::new("git_lire".into(), json!({"action": "blame"}), None)
            .eval(&config_rwx())
            .unwrap_err()
            .to_string();
        assert!(erreur.contains("fichier"), "{erreur}");
        let erreur = ToolCall::new("git_lire".into(), json!({"action": "push"}), None)
            .eval(&config_rwx())
            .unwrap_err()
            .to_string();
        assert!(erreur.contains("action inconnue"), "{erreur}");
    }

    #[test]
    fn executer_commande_avec_flux_envoie_les_lignes() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let out = executer_commande_avec_flux("echo un; echo deux; exit 2", Some(tx)).unwrap();
        assert_eq!(out["code"], 2);
        let mut lignes = vec![];
        while let Ok(ligne) = rx.try_recv() {
            lignes.push(ligne);
        }
        assert_eq!(lignes, vec!["un", "deux"]);
    }

    #[test]
    fn interruption_arrete_une_commande_longue() {
        let drapeau = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let drapeau_thread = drapeau.clone();
        let debut = std::time::Instant::now();
        let fil = std::thread::spawn(move || executer_avec("sleep 20", None, &drapeau_thread));
        std::thread::sleep(Duration::from_millis(200));
        drapeau.store(true, std::sync::atomic::Ordering::Relaxed);
        let resultat = fil.join().unwrap();
        assert!(resultat.unwrap_err().to_string().contains("interrompue"));
        assert!(debut.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn interruption_tue_aussi_les_processus_fils_du_groupe() {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let drapeau = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let drapeau_thread = drapeau.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let fil = std::thread::spawn(move || {
            executer_avec("sleep 30 </dev/null >/dev/null 2>&1 & echo $!; wait", Some(tx), &drapeau_thread)
        });
        let pid_fils: i32 = loop {
            if let Ok(ligne) = rx.try_recv() {
                if let Ok(pid) = ligne.trim().parse::<i32>() {
                    break pid;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(unsafe { kill(pid_fils, 0) } == 0, "le sous-processus devrait tourner avant interruption");
        drapeau.store(true, std::sync::atomic::Ordering::Relaxed);
        let resultat = fil.join().unwrap();
        assert!(resultat.unwrap_err().to_string().contains("interrompue"));
        // Laisser quelques millisecondes au noyau pour nettoyer le processus fils tué.
        let mut mort = false;
        for _ in 0..30 {
            if unsafe { kill(pid_fils, 0) } != 0 {
                mort = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(mort, "le sous-processus {pid_fils} aurait dû être tué avec son groupe");
    }

    #[test]
    fn cmd_run_en_direct_diffuse_encadre_lignes_et_code() {
        reinitialiser_interruption();
        let commande = "printf 'alpha\\nbeta\\n'; exit 3";
        memoriser_pour_session(&format!("cmd:{commande}"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let appel = ToolCall::new("cmd_run".into(), json!({"commande": commande}), None);
        let sortie = appel.eval_avec_progres(&config_rwx(), Some(&tx)).unwrap();
        assert_eq!(sortie["code"], 3);
        let mut recues = vec![];
        while let Ok(Progres::Ligne(ligne)) = rx.try_recv() {
            recues.push(ligne);
        }
        assert_eq!(
            recues,
            vec![
                format!("┌ sortie · {commande}"),
                "│ alpha".to_string(),
                "│ beta".to_string(),
                "└ code 3".to_string(),
            ]
        );
    }

    #[test]
    fn fs_glob_code_symboles_et_fs_grep_contexte() {
        let dir = dossier_test("exploration");
        fs::create_dir_all(dir.join("src/sous")).unwrap();
        fs::write(
            dir.join("src/lib.rs"),
            "// en-tête\npub struct Moteur {\n    actif: bool,\n}\n\nimpl Moteur {\n    pub async fn demarrer(&self) {}\n}\n",
        )
        .unwrap();
        fs::write(dir.join("src/sous/outil.py"), "class Analyseur:\n    def lancer(self):\n        pass\n").unwrap();

        // 1. fs_glob
        let glob = ToolCall::new("fs_glob".into(), json!({"motif": "**/*.py", "path": dir}), None)
            .eval(&config_rwx())
            .unwrap();
        let fichiers = glob["fichiers"].as_array().unwrap();
        assert_eq!(fichiers.len(), 1);
        assert!(fichiers[0].as_str().unwrap().ends_with("src/sous/outil.py"));

        // 2. code_symboles
        let sym = ToolCall::new("code_symboles".into(), json!({"path": dir}), None)
            .eval(&config_rwx())
            .unwrap();
        let liste = sym["symboles"].as_array().unwrap();
        let joint = serde_json::to_string(liste).unwrap();
        assert!(joint.contains("src/lib.rs:2: pub struct Moteur"), "{joint}");
        assert!(joint.contains("src/lib.rs:6: impl Moteur"), "{joint}");
        assert!(joint.contains("src/lib.rs:7:   pub async fn demarrer(&self)"), "{joint}");
        assert!(joint.contains("src/sous/outil.py:1: class Analyseur:"), "{joint}");
        assert!(joint.contains("src/sous/outil.py:2:   def lancer(self):"), "{joint}");

        // 3. fs_grep avec contexte=1
        let grep = ToolCall::new(
            "fs_grep".into(),
            json!({"motif": "actif: bool", "path": dir.join("src/lib.rs"), "contexte": 1}),
            None,
        )
        .eval(&config_rwx())
        .unwrap();
        let res = grep["resultats"].as_array().unwrap();
        assert_eq!(res.len(), 3, "{res:?}");
        assert!(res[0].as_str().unwrap().ends_with("-2- pub struct Moteur {"));
        assert!(res[1].as_str().unwrap().ends_with(":3:     actif: bool,"));
        assert!(res[2].as_str().unwrap().ends_with("-4- }"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn edition_approximative_refuse_fins_mixtes_et_chevauchements() {
        let err = remplacer_intelligent("avant\r\n  cible   \nfin\r\n", "  cible\n", "  autre\n", false, "test", "")
            .unwrap_err().to_string();
        assert!(err.contains("fins de ligne mixtes"), "{err}");
        let err = remplacer_intelligent("x \nx \nx \n", "x\nx\n", "y\n", true, "test", "")
            .unwrap_err().to_string();
        assert!(err.contains("chevauchantes"), "{err}");
    }

    #[test]
    fn fs_edit_tolere_espaces_indentation_et_donne_extrait_proche() {
        let dir = dossier_test("edit-intelligent");
        let fichier = dir.join("code.rs");
        let config = config_rwx();

        // 1. Espaces de fin de ligne ignorées.
        fs::write(&fichier, "fn un() {\n    let x = 1;   \n}\n").unwrap();
        let out = ToolCall::new(
            "fs_edit".into(),
            json!({"path": fichier, "old": "    let x = 1;\n", "new": "    let x = 2;\n"}),
            None,
        )
        .eval(&config)
        .unwrap();
        assert_eq!(out["methode"], "espaces-fin");
        assert_eq!(fs::read_to_string(&fichier).unwrap(), "fn un() {\n    let x = 2;\n}\n");

        // 2. Indentation relative (bloc décalé de 4 espaces) réalignée sur le fichier.
        fs::write(&fichier, "impl A {\n        fn f() {\n            x();\n        }\n}\n").unwrap();
        let out = ToolCall::new(
            "fs_edit".into(),
            json!({
                "path": fichier,
                "old": "    fn f() {\n        x();\n    }\n",
                "new": "    fn f() {\n        y();\n    }\n"
            }),
            None,
        )
        .eval(&config)
        .unwrap();
        assert_eq!(out["methode"], "indentation");
        assert_eq!(
            fs::read_to_string(&fichier).unwrap(),
            "impl A {\n        fn f() {\n            y();\n        }\n}\n"
        );

        // 3. Introuvable : extrait numéroté autour de la ligne la plus proche.
        let err = ToolCall::new(
            "fs_edit".into(),
            json!({"path": fichier, "old": "fn inexistante() {\n    rien();\n}", "new": "x"}),
            None,
        )
        .eval(&config)
        .unwrap_err()
        .to_string();
        assert!(err.contains("Extrait le plus proche"), "{err}");
        assert!(err.contains("lignes "), "{err}");
        assert!(err.contains("fn f() {"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn code_usages_separe_definitions_et_usages_au_mot_entier() {
        let dir = dossier_test("usages");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("src/lib.rs"),
            "// fn cible() en commentaire\nfn cible() {}\nfn appel() { cible(); let cible2 = 1; }\n",
        )
        .unwrap();
        fs::write(dir.join("src/classe.py"), "# class Cible\nclass Cible:\n    def autre(self):\n        pass\n").unwrap();

        let out = ToolCall::new("code_usages".into(), json!({"symbole": "cible", "path": dir}), None)
            .eval(&config_rwx())
            .unwrap();
        let defs = out["definitions"].as_array().unwrap();
        let usages = out["usages"].as_array().unwrap();
        let defs_joint = serde_json::to_string(defs).unwrap();
        let usages_joint = serde_json::to_string(usages).unwrap();
        assert_eq!(defs.len(), 1, "{defs_joint}");
        assert!(defs_joint.contains("src/lib.rs:2: fn cible() {}"), "{defs_joint}");
        assert_eq!(usages.len(), 1, "{usages_joint}");
        assert!(usages_joint.contains("src/lib.rs:3:"), "{usages_joint}");
        assert!(!est_occurrence_mot_entier("let cible2 = 1;", "cible"));
        assert!(!defs_joint.contains("commentaire"), "{defs_joint}");

        // Borne par mot entier et définition Python.
        let out = ToolCall::new("code_usages".into(), json!({"symbole": "Cible", "path": dir}), None)
            .eval(&config_rwx())
            .unwrap();
        let defs = out["definitions"].as_array().unwrap();
        assert_eq!(defs.len(), 1, "{defs:?}");
        assert!(defs[0].as_str().unwrap().contains("src/classe.py:2:"), "{defs:?}");

        assert!(est_occurrence_mot_entier("let run = 1;", "run"));
        assert!(!est_occurrence_mot_entier("cmd_run();", "run"));
        assert!(!est_occurrence_mot_entier("dry_run();", "run"));
        assert!(est_declaration_symbole("rs", "pub async fn demarrer(&self) {", "demarrer"));
        assert!(est_declaration_symbole("rs", "impl Moteur {", "Moteur"));
        assert!(!est_declaration_symbole("rs", "    demarrer();", "demarrer"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fs_multi_edit_est_atomique_tout_ou_rien() {
        let dir = dossier_test("multi-edit");
        let fichier = dir.join("code.rs");
        fs::write(&fichier, "fn un() -> i32 { 1 }\nfn deux() -> i32 { 2 }\n").unwrap();

        // Échec sur la 2e modification -> le fichier sur disque reste strictement inchangé !
        let err = ToolCall::new(
            "fs_multi_edit".into(),
            json!({
                "path": fichier,
                "modifications": [
                    {"old": "fn un() -> i32 { 1 }", "new": "fn un() -> i64 { 1 }"},
                    {"old": "introuvable", "new": "x"}
                ]
            }),
            None,
        )
        .eval(&config_rwx())
        .unwrap_err()
        .to_string();
        assert!(err.contains("Modification #2"), "{err}");
        assert_eq!(
            fs::read_to_string(&fichier).unwrap(),
            "fn un() -> i32 { 1 }\nfn deux() -> i32 { 2 }\n"
        );

        // Succès des 2 modifications d'un coup.
        let out = ToolCall::new(
            "fs_multi_edit".into(),
            json!({
                "path": fichier,
                "modifications": [
                    {"old": "fn un() -> i32 { 1 }", "new": "fn un() -> i64 { 1 }"},
                    {"old": "fn deux() -> i32 { 2 }", "new": "fn deux() -> i64 { 2 }"}
                ]
            }),
            None,
        )
        .eval(&config_rwx())
        .unwrap();
        assert_eq!(out["modifications_appliquees"], 2);
        assert_eq!(
            fs::read_to_string(&fichier).unwrap(),
            "fn un() -> i64 { 1 }\nfn deux() -> i64 { 2 }\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
