use super::*;

use super::dialogue::{A_REDESSINER, TUI_ACTIF};
use super::presentation::{self, couleur, LigneStylee};
use super::saisie::Saisie;
use super::selection;
use crate::utils::IS_STDOUT_TERMINAL;
use unicode_width::UnicodeWidthChar;

use anyhow::Result;
use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyCode,
        KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState},
    Frame, Terminal,
};
use reedline::Completer;
use std::io::{stdout, Stdout};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub(super) fn wrap_line(line: &str, width: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    let mut columns = 0;
    for ch in line.chars().filter(|ch| !ch.is_control()) {
        let size = ch.width().unwrap_or(0);
        if columns + size > width && columns > 0 {
            rows.push(String::new());
            columns = 0;
        }
        rows.last_mut().unwrap().push(ch);
        columns += size;
    }
    rows
}

/// Coupe un texte trop long en le signalant par « … ».
fn abreger(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if largeur_texte(text) <= width {
        return wrap_line(text, width).remove(0);
    }
    format!("{}…", if width > 1 { wrap_line(text, width - 1).remove(0) } else { String::new() })
}

fn largeur_texte(texte: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(texte)
}

// Une palette limitée reste lisible sur les terminaux à 16 couleurs.
pub(super) fn accent(color: Color) -> Color {
    if *crate::utils::NO_COLOR {
        Color::Reset
    } else {
        color
    }
}

/// Couleur de l’agent actif : elle teinte l’étiquette et la saisie, pour savoir à qui on parle.
fn couleur_agent(nom: Option<&str>) -> Color {
    match nom {
        Some("code") => Color::Cyan,
        Some("plan") => Color::Magenta,
        Some("analyst") => Color::Green,
        Some(_) => Color::Yellow,
        None => Color::Gray,
    }
}

/// Niveau de permission en clair.
fn permission_en_clair(niveau: &str) -> (&'static str, Color) {
    match niveau {
        "r--" => ("lecture seule", Color::Green),
        "rw-" => ("lecture et écriture", Color::Yellow),
        _ => ("écriture et commandes", Color::Yellow),
    }
}

/// Vrai si la liste `use_tools` ne contient que des outils intégrés de lecture.
fn outils_en_lecture(outils: &str) -> bool {
    outils.split(',').map(str::trim).all(|outil| {
        matches!(
            outil,
            "" | "fs_read" | "fs_list" | "fs_grep" | "fs_glob" | "code_symboles" | "code_usages" | "git_lire" | "todo"
        )
    })
}

/// Dossier courant, avec `~` pour le dossier personnel.
fn dossier_court() -> String {
    let dossier = std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default();
    match std::env::var("HOME") {
        Ok(maison) if !maison.is_empty() => match dossier.strip_prefix(&maison) {
            Some(reste) if reste.is_empty() || reste.starts_with('/') => format!("~{reste}"),
            _ => dossier,
        },
        _ => dossier,
    }
}

/// Branche Git du dossier courant, lue dans `.git/HEAD` (appelé à chaque image : pas de processus).
fn branche_git() -> Option<String> {
    let dossier = std::env::current_dir().ok()?;
    let tete = dossier.ancestors().find_map(|d| std::fs::read_to_string(d.join(".git/HEAD")).ok())?;
    tete.trim().strip_prefix("ref: refs/heads/").map(str::to_owned)
}

fn tui_session_names(config: &GlobalConfig) -> Vec<String> {
    let cfg = config.read();
    let mut names = cfg.list_sessions();
    if let Some(active) = cfg.session.as_ref().map(|s| s.name().to_string()) {
        if !names.iter().any(|name| name == &active) {
            names.insert(0, active);
        }
    }
    names
}

/// Demande de l’utilisateur dans l’historique : une ligne préfixée par ligne tapée.
fn lignes_vous(texte: &str) -> Vec<String> {
    texte.lines().map(|ligne| format!("vous> {ligne}")).collect()
}

/// Repères affichés au début d’une conversation vide.
fn conseils() -> Vec<String> {
    [
        "",
        "- `Tab` change d’agent : build, plan, analyst",
        "- `.` ouvre la liste des commandes",
        "- `!commande` lance une commande shell sans passer par le modèle",
        "- `↑` rappelle la demande précédente, `Alt+Entrée` va à la ligne",
    ]
    .map(str::to_owned)
    .to_vec()
}

fn seed_history(config: &GlobalConfig) -> Vec<String> {
    let cfg = config.read();
    if let Some(session) = &cfg.session {
        let echanges = session.chat_history();
        if echanges.is_empty() {
            let mut lines = vec![String::new(), format!("Session « {} » prête.", session.name())];
            lines.extend(conseils());
            return lines;
        }
        let mut lines = vec![format!("Session « {} » reprise.", session.name())];
        for (who, text) in echanges {
            if who == "vous" {
                lines.extend(lignes_vous(&text));
                continue;
            }
            let mut parts = text.lines();
            if let Some(first) = parts.next() {
                lines.push(format!("{who}> {first}"));
                lines.extend(parts.map(str::to_owned));
            }
        }
        return lines;
    }
    drop(cfg);
    let mut lines = vec![
        format!("Bienvenue dans {} — agents de développement en français.", crate::utils::APP_NAME),
    ];
    lines.extend(conseils());
    if let Some(last) = config.read().last_message.clone() {
        let reponse = crate::utils::strip_think_tag(&last.output);
        let reponse = reponse.trim_start();
        if !reponse.is_empty() {
            lines.extend(format!("aichat> {reponse}").lines().map(str::to_owned));
        }
    }
    lines
}

async fn switch_session(config: &GlobalConfig, target: Option<&str>) -> Result<Vec<String>> {
    {
        let cfg = config.read();
        let current = cfg.session.as_ref().map(|session| session.name().to_string());
        if current.as_deref() == target {
            return Ok(seed_history(config));
        }
        let has_agent = cfg.agent.is_some();
        drop(cfg);
        if has_agent {
            config.write().exit_agent_session()?;
        } else {
            config.write().exit_session()?;
        }
    }
    if let Some(name) = target {
        config.write().use_session(Some(name))?;
    }
    Ok(seed_history(config))
}

/// Réponse finale mise en forme : le code est encadré, sans les balises ``` brutes.
fn mise_en_forme_reponse(reponse: &str) -> Vec<String> {
    let mut lignes = vec![];
    let mut dans_code = false;
    for ligne in reponse.lines() {
        if ligne.trim_start().starts_with("```") {
            if dans_code {
                lignes.push("└".to_string());
            } else {
                let langue = ligne.trim().trim_start_matches('`');
                lignes.push(format!("┌ code {langue}").trim_end().to_string());
            }
            dans_code = !dans_code;
        } else if dans_code {
            lignes.push(format!("│ {ligne}"));
        } else {
            lignes.push(ligne.to_string());
        }
    }
    lignes
}

/// Ajoute une progression reçue : une ligne terminée rejoint l’historique, un fragment reste en cours.
fn appliquer_progres(history: &mut Vec<String>, live: &mut Option<String>, evt: Progres) {
    match evt {
        Progres::Ligne(ligne) => {
            history.push(ligne);
            *live = None;
        }
        Progres::Partiel(partiel) => *live = Some(partiel),
    }
}

/// Historique affiché, avec le fragment en cours en fin de liste.
fn vue_avec_direct(history: &[String], live: &Option<String>) -> Vec<String> {
    let mut vue = history.to_vec();
    if let Some(partiel) = live {
        vue.extend(partiel.lines().map(str::to_owned));
    }
    vue
}

/// Commandes `.xxx` ou fichiers `@chemin` proposés pendant la saisie.
fn menu_entries(completer: &mut super::completer::ReplCompleter, input: &str) -> Vec<(String, String)> {
    if input.starts_with('.') && !input.contains(char::is_whitespace) {
        return completer
            .complete(input, input.len())
            .into_iter()
            .map(|suggestion| {
                (
                    suggestion.value.trim_end().to_string(),
                    suggestion.description.unwrap_or_default(),
                )
            })
            .collect();
    }
    if let Some((_, fragment)) = dernier_mot_arobase(input) {
        if let Ok(dossier) = std::env::current_dir() {
            return completer_fichiers_arobase(&dossier, fragment);
        }
    }
    vec![]
}

/// Si la saisie se termine par `@fragment` (sans espace ni `:`), renvoie l’indice d’octet de `@` et `fragment`.
fn dernier_mot_arobase(input: &str) -> Option<(usize, &str)> {
    let pos = input.rfind('@')?;
    if pos > 0 {
        let precedent = input[..pos].chars().next_back()?;
        if !precedent.is_whitespace() {
            return None;
        }
    }
    let fragment = &input[pos + 1..];
    if fragment.contains(char::is_whitespace) || fragment.contains(':') {
        return None;
    }
    Some((pos, fragment))
}

fn completer_fichiers_arobase(racine: &Path, fragment: &str) -> Vec<(String, String)> {
    let cible = fragment.to_lowercase();
    let mut fichiers = crate::function::lister_fichiers_projet(racine, 300);
    fichiers.retain(|f| f.to_lowercase().contains(&cible));
    fichiers.sort_by_key(|f| {
        let fl = f.to_lowercase();
        let nom = fl.rsplit('/').next().unwrap_or(&fl);
        let rang = if fl.starts_with(&cible) || nom.starts_with(&cible) { 0 } else { 1 };
        (rang, f.len(), f.clone())
    });
    fichiers
        .into_iter()
        .take(15)
        .map(|f| (format!("@{f}"), "Joindre ce fichier (ou @chemin:debut-fin)".to_string()))
        .collect()
}

/// Remplace le fragment `@…` final de `input` par la suggestion choisie (`@chemin `).
fn remplacer_mention_arobase(input: &str, choix: &str) -> String {
    match dernier_mot_arobase(input) {
        Some((pos, _)) => format!("{}{choix} ", &input[..pos]),
        None => format!("{input} {choix} "),
    }
}

/// Joint en annexe les extraits numérotés de chaque `@chemin` ou `@chemin:debut-fin` valide trouvé dans `texte`.
fn enrichir_mentions_arobase(config: &GlobalConfig, texte: &str, racine: &Path) -> (String, Vec<String>) {
    const LIGNES_JOINTES_MAX: usize = 200;
    let mut annexes = vec![];
    let mut resumes = vec![];
    let mut vus = std::collections::HashSet::new();

    for brut in texte.split_whitespace() {
        let Some(jeton) = brut.strip_prefix('@') else {
            continue;
        };
        let jeton = jeton.trim_end_matches([',', ';', '.', ')', ']', '?', '!']);
        if jeton.is_empty() || !vus.insert(jeton.to_string()) {
            continue;
        }
        let (chemin_str, plage) = match jeton.split_once(':') {
            Some((c, p)) => (c, parser_plage_mention(p)),
            None => (jeton, None),
        };
        let chemin_rel = Path::new(chemin_str);
        if chemin_rel.is_absolute()
            || chemin_rel
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            continue;
        }
        let cible = racine.join(chemin_rel);
        if config.read().perm_guard_read(&cible).is_err() {
            continue;
        }
        if cible.is_dir() {
            let fichiers = crate::function::lister_fichiers_projet(&cible, 120);
            if !fichiers.is_empty() {
                annexes.push(format!(
                    "--- Répertoire joint : {chemin_str} ({} fichier(s) dans l’arborescence) ---\n{}",
                    fichiers.len(),
                    fichiers.join("\n")
                ));
                resumes.push(format!(
                    "📎 joint : répertoire {chemin_str} ({} fichier(s) listés)",
                    fichiers.len()
                ));
            }
            continue;
        }
        if !cible.is_file() {
            continue;
        }
        let Ok(contenu) = std::fs::read_to_string(&cible) else {
            continue;
        };
        if contenu.contains('\0') {
            continue;
        }
        let toutes: Vec<&str> = contenu.lines().collect();
        let total = toutes.len();
        if total == 0 {
            annexes.push(format!("--- Fichier joint : {chemin_str} (vide) ---"));
            resumes.push(format!("📎 joint : {chemin_str} (vide)"));
            continue;
        }
        let (deb, fin) = match plage {
            Some((d, f)) => {
                let d = d.max(1).min(total);
                let f = f.max(d).min(total).min(d + LIGNES_JOINTES_MAX - 1);
                (d, f)
            }
            None => (1, total.min(LIGNES_JOINTES_MAX)),
        };
        let numerote = toutes[deb - 1..fin]
            .iter()
            .enumerate()
            .map(|(i, l)| format!("{}: {l}", deb + i))
            .collect::<Vec<_>>()
            .join("\n");
        let note_tronque = if fin < total && plage.is_none() {
            format!(" (tronqué à {fin}/{total} lignes)")
        } else {
            String::new()
        };
        annexes.push(format!(
            "--- Fichier joint : {chemin_str} (lignes {deb}-{fin} sur {total}) ---\n{numerote}"
        ));
        resumes.push(format!("📎 joint : {chemin_str} (lignes {deb}-{fin}{note_tronque})"));
    }

    if annexes.is_empty() {
        (texte.to_string(), resumes)
    } else {
        (
            format!("{texte}\n\n# Contexte joint par l’utilisateur (@fichier)\n{}", annexes.join("\n\n")),
            resumes,
        )
    }
}

fn parser_plage_mention(spec: &str) -> Option<(usize, usize)> {
    if let Some((a, b)) = spec.split_once('-') {
        let deb = a.parse::<usize>().ok()?;
        let fin = b.parse::<usize>().ok()?;
        Some((deb, fin))
    } else {
        let ligne = spec.parse::<usize>().ok()?;
        Some((ligne, ligne))
    }
}

/// Pour l’accueil (rendu crossterm dédié) : entrer sur l’écran alternatif.
pub(super) fn enter_screen(out: &mut Stdout) -> Result<()> {
    terminal::enable_raw_mode()?;
    if let Err(err) = execute!(
        out,
        EnterAlternateScreen,
        crossterm::cursor::Hide,
        EnableMouseCapture,
        EnableBracketedPaste
    ) {
        let _ = terminal::disable_raw_mode();
        return Err(err.into());
    }
    Ok(())
}

/// Pour l’accueil : quitter l’écran alternatif et rendre le terminal au REPL.
pub(super) fn leave_screen(out: &mut Stdout) -> Result<()> {
    let screen = execute!(
        out,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        crossterm::cursor::Show,
        crossterm::style::ResetColor
    );
    let raw = terminal::disable_raw_mode();
    screen?;
    raw?;
    Ok(())
}

/// Terminal du TUI, construit sur ratatui (backend crossterm).
struct Tui {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    defilement: Defilement,
    panneau: bool,
}

/// Défilement de la conversation, compté en lignes depuis le bas (0 = dernière ligne visible).
#[derive(Default)]
struct Defilement {
    lignes: usize,
    /// (largeur, nombre de lignes) du dessin précédent : la vue reste fixe quand du texte arrive.
    precedent: (usize, usize),
    /// Montrer l’historique à partir de cet élément au prochain dessin (longue sortie de commande).
    depuis: Option<usize>,
    /// Géométrie de la barre de défilement verticale : `(colonne_x, haut_y, hauteur, max_scroll)`.
    barre: Option<(u16, u16, u16, usize)>,
    /// Vrai tant que l’utilisateur maintient le clic gauche sur la barre de défilement.
    glisse_barre: bool,
}

impl Defilement {
    fn monter(&mut self, lignes: usize) {
        self.lignes = self.lignes.saturating_add(lignes);
    }

    fn descendre(&mut self, lignes: usize) {
        self.lignes = self.lignes.saturating_sub(lignes);
    }

    fn bas(&mut self) {
        self.lignes = 0;
        self.depuis = None;
    }

    /// Positionne le défilement selon l’ordonnée `row` cliquée sur la barre verticale.
    fn positionner_par_souris(&mut self, row: u16) {
        let Some((_, y, h, max_scroll)) = self.barre else {
            return;
        };
        if max_scroll == 0 || h <= 1 {
            self.lignes = 0;
            return;
        }
        let piste_haut = y.saturating_add(1);
        let piste_h = h.saturating_sub(2);
        if row <= y {
            self.lignes = max_scroll;
        } else if row >= y + h - 1 || piste_h == 0 {
            self.lignes = 0;
        } else {
            let rel = row.saturating_sub(piste_haut).min(piste_h.saturating_sub(1)) as usize;
            let denom = (piste_h.saturating_sub(1)).max(1) as usize;
            let debut_cible = (rel * max_scroll + denom / 2) / denom;
            self.lignes = max_scroll.saturating_sub(debut_cible);
        }
    }

    fn sur_barre(&self, column: u16, row: u16) -> bool {
        self.barre
            .is_some_and(|(bx, by, bh, _)| column == bx && row >= by && row < by.saturating_add(bh))
    }

    /// Ajuste la position au contenu et renvoie les bornes `[début, fin[` des lignes visibles.
    fn cadrer(&mut self, largeur: usize, total: usize, hauteur: usize) -> (usize, usize) {
        if self.lignes > 0 && self.precedent.0 == largeur {
            self.lignes = self.lignes.saturating_add(total.saturating_sub(self.precedent.1));
        }
        self.precedent = (largeur, total);
        self.lignes = self.lignes.min(total.saturating_sub(hauteur));
        let fin = total - self.lignes;
        (fin.saturating_sub(hauteur), fin)
    }
}

/// Ce que le TUI affiche à un instant donné.
#[derive(Clone, Copy, Default)]
struct Vue<'a> {
    menu: &'a [(String, String)],
    menu_sel: usize,
    /// Activité en cours, affichée au-dessus de la saisie.
    occupe: Option<&'a str>,
    /// Message passager (copie, rappel…), effacé à la touche suivante.
    avis: Option<&'a str>,
}

impl Tui {
    fn enter() -> Result<Self> {
        if !*IS_STDOUT_TERMINAL {
            bail!("Aucun TTY pour le TUI");
        }
        terminal::enable_raw_mode()?;
        let mut out = stdout();
        if let Err(err) = execute!(
            out,
            EnterAlternateScreen,
            crossterm::cursor::Hide,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            let _ = terminal::disable_raw_mode();
            return Err(err.into());
        }
        let mut terminal = Terminal::new(CrosstermBackend::new(out))?;
        terminal.clear()?;
        TUI_ACTIF.store(true, Ordering::Relaxed);
        Ok(Self {
            terminal,
            defilement: Defilement::default(),
            panneau: true,
        })
    }

    /// Rend la main au terminal (invite externe, sortie) ; l’écran alternatif est conservé.
    fn pause(&mut self) -> Result<()> {
        TUI_ACTIF.store(false, Ordering::Relaxed);
        execute!(
            self.terminal.backend_mut(),
            DisableBracketedPaste,
            DisableMouseCapture,
            crossterm::cursor::Show,
            crossterm::style::ResetColor
        )?;
        terminal::disable_raw_mode()?;
        Ok(())
    }

    /// Efface l’écran pour une invite externe (inquire) hors du rendu ratatui.
    fn effacer(&mut self) -> Result<()> {
        execute!(
            self.terminal.backend_mut(),
            Clear(ClearType::All),
            crossterm::cursor::MoveTo(0, 0)
        )?;
        Ok(())
    }

    /// Reprend le plein écran après pause et force un redessin complet.
    fn resume(&mut self) -> Result<()> {
        terminal::enable_raw_mode()?;
        execute!(
            self.terminal.backend_mut(),
            crossterm::cursor::Hide,
            EnableMouseCapture,
            EnableBracketedPaste
        )?;
        self.terminal.clear()?;
        TUI_ACTIF.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn leave(&mut self) -> Result<()> {
        TUI_ACTIF.store(false, Ordering::Relaxed);
        let screen = execute!(
            self.terminal.backend_mut(),
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            crossterm::cursor::Show,
            crossterm::style::ResetColor
        );
        let raw = terminal::disable_raw_mode();
        screen?;
        raw?;
        Ok(())
    }

    fn draw(&mut self, config: &GlobalConfig, history: &[String], saisie: &Saisie, vue: Vue) -> Result<()> {
        if A_REDESSINER.swap(false, Ordering::Relaxed) {
            self.terminal.clear()?;
        }
        let (defilement, panneau) = (&mut self.defilement, self.panneau);
        self.terminal.draw(|frame| render(frame, config, history, saisie, defilement, panneau, vue))?;
        Ok(())
    }
}

/// Nombre maximal de lignes visibles dans la saisie et dans le menu des commandes.
const SAISIE_MAX: usize = 8;
const MENU_MAX: usize = 10;

fn ligne(morceaux: LigneStylee) -> Line<'static> {
    Line::from(morceaux.into_iter().map(|(texte, style)| Span::styled(texte, style)).collect::<Vec<_>>())
}

/// Dessine toute l’interface dans le tampon ratatui (diff minimal, pas de clignotement).
fn render(
    frame: &mut Frame,
    config: &GlobalConfig,
    history: &[String],
    saisie: &Saisie,
    defilement: &mut Defilement,
    panneau: bool,
    vue: Vue,
) {
    let zone = frame.area();
    let width = zone.width as usize;
    let height = zone.height as usize;
    if height < 10 || width < 20 {
        frame.render_widget(Paragraph::new("Terminal trop petit"), zone);
        return;
    }
    let agent = config.read().agent.as_ref().map(|agent| agent.name().to_string());
    let teinte = couleur_agent(agent.as_deref());
    let (lignes_saisie, (curseur_x, curseur_y)) = saisie.lignes(width - 6);
    let saisie_rows = lignes_saisie.len().min(SAISIE_MAX).min(height - 8);
    let menu_rows = vue.menu.len().min(MENU_MAX).min(height.saturating_sub(saisie_rows + 7));
    let [header_area, _, body_area, statut_area, menu_area, saisie_area, footer_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(menu_rows as u16),
        Constraint::Length(saisie_rows as u16 + 2),
        Constraint::Length(1),
    ])
    .areas(zone);

    frame.render_widget(Paragraph::new(ligne(ligne_entete(config, agent.as_deref(), width))), header_area);

    let panneau_width = if panneau && width >= 100 { (width * 3 / 10).min(44) } else { 0 };
    let [chat_area, panneau_area] = Layout::horizontal([
        Constraint::Min(1),
        Constraint::Length(panneau_width as u16),
    ])
    .areas(body_area);

    // Conversation : la position reste fixe quand du texte arrive plus bas.
    // La dernière colonne à droite de `chat_area` est réservée à la barre de défilement verticale.
    let avec_barre = chat_area.width >= 6 && chat_area.height >= 3;
    let chat_texte_area = if avec_barre {
        Rect {
            width: chat_area.width - 1,
            ..chat_area
        }
    } else {
        chat_area
    };
    let chat_width = chat_texte_area.width as usize;
    let chat_rows = chat_texte_area.height as usize;
    let rendu = presentation::rendre(history, chat_width);
    if let Some(depuis) = defilement.depuis.take() {
        let suite = presentation::rendre(&history[depuis.min(history.len())..], chat_width).len();
        defilement.lignes = suite.saturating_sub(chat_rows);
        defilement.precedent = (0, 0);
    }
    let (debut, fin) = defilement.cadrer(chat_width, rendu.len(), chat_rows);
    selection::enregistrer_vue(chat_texte_area, debut, rendu.iter().map(presentation::texte_brut).collect());
    let visibles: Vec<Line> =
        rendu[debut..fin].iter().enumerate().map(|(i, l)| selection::rendre_ligne(debut + i, l)).collect();
    frame.render_widget(Paragraph::new(visibles), chat_texte_area);

    if avec_barre {
        let max_scroll = rendu.len().saturating_sub(chat_rows);
        let zone_barre = Rect {
            x: chat_area.x + chat_area.width - 1,
            y: chat_area.y,
            width: 1,
            height: chat_area.height,
        };
        defilement.barre = Some((zone_barre.x, zone_barre.y, zone_barre.height, max_scroll));
        let couleur_pouce = if max_scroll > 0 { teinte } else { Color::DarkGray };
        let barre = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(Some("▲"))
            .end_symbol(Some("▼"))
            .track_symbol(Some("│"))
            .thumb_symbol("█")
            .track_style(couleur(Color::DarkGray))
            .begin_style(couleur(Color::DarkGray))
            .end_style(couleur(Color::DarkGray))
            .thumb_style(couleur(couleur_pouce));
        let mut etat_barre = ScrollbarState::new(max_scroll + 1)
            .viewport_content_length(chat_rows.max(1))
            .position(debut);
        frame.render_stateful_widget(barre, zone_barre, &mut etat_barre);
    } else {
        defilement.barre = None;
    }

    if panneau_width > 0 {
        let bord = Block::default().borders(Borders::LEFT).border_style(couleur(Color::DarkGray));
        let interieur = bord.inner(panneau_area);
        frame.render_widget(bord, panneau_area);
        let lignes: Vec<Line> =
            lignes_panneau(config, history, interieur.width as usize).into_iter().map(ligne).collect();
        frame.render_widget(Paragraph::new(lignes), interieur);
    }

    let (statut, style) = if let Some(avis) = vue.avis {
        (avis.to_string(), couleur(Color::Yellow))
    } else if let Some(occupe) = vue.occupe {
        (occupe.to_string(), couleur(teinte))
    } else if defilement.lignes > 0 {
        (format!("↓ {} lignes plus bas · Fin pour y revenir", defilement.lignes), couleur(Color::Yellow))
    } else {
        (String::new(), Style::default())
    };
    frame.render_widget(Paragraph::new(Span::styled(abreger(&format!(" {statut}"), width), style)), statut_area);

    if menu_rows > 0 {
        let premier = (vue.menu_sel + 1).saturating_sub(menu_rows);
        let colonne = vue.menu.iter().map(|(nom, _)| largeur_texte(nom)).max().unwrap_or(0).min(width / 2);
        let lignes: Vec<Line> = vue
            .menu
            .iter()
            .enumerate()
            .skip(premier)
            .take(menu_rows)
            .map(|(i, (nom, description))| {
                let choisi = i == vue.menu_sel;
                let marque = if choisi { " › " } else { "   " };
                let nom = format!("{marque}{nom:<colonne$}  ");
                let place = width.saturating_sub(largeur_texte(&nom));
                let gras = Style::default().add_modifier(Modifier::BOLD);
                let (style_nom, style_description) =
                    if choisi { (couleur(teinte).patch(gras), gras) } else { (couleur(teinte), couleur(Color::DarkGray)) };
                ligne(vec![(nom, style_nom), (abreger(description, place), style_description)])
            })
            .collect();
        frame.render_widget(Paragraph::new(lignes), menu_area);
    }

    // Saisie : elle grandit avec le texte ; sa couleur est celle de l’agent.
    let cadre = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(couleur(if vue.occupe.is_some() { Color::DarkGray } else { teinte }));
    frame.render_widget(cadre, saisie_area);
    let premiere = (curseur_y + 1).saturating_sub(saisie_rows);
    let texte: Vec<Line> = if saisie.est_vide() {
        let invite = if vue.occupe.is_some() { "Préparez la demande suivante…" } else { "Votre demande…" };
        vec![ligne(vec![("› ".into(), couleur(teinte)), (invite.into(), couleur(Color::DarkGray))])]
    } else {
        lignes_saisie
            .into_iter()
            .enumerate()
            .skip(premiere)
            .take(saisie_rows)
            .map(|(i, texte)| {
                let marque = if i == 0 { "› " } else { "  " };
                ligne(vec![(marque.into(), couleur(teinte)), (texte, Style::default())])
            })
            .collect()
    };
    let zone_texte = Rect {
        x: saisie_area.x + 2,
        y: saisie_area.y + 1,
        width: saisie_area.width - 4,
        height: saisie_rows as u16,
    };
    frame.render_widget(Paragraph::new(texte), zone_texte);
    frame.set_cursor_position((
        zone_texte.x + 2 + curseur_x as u16,
        zone_texte.y + (curseur_y - premiere) as u16,
    ));

    frame.render_widget(
        Paragraph::new(ligne(ligne_pied(config, vue, !saisie.est_vide(), width))),
        footer_area,
    );
}

/// En-tête : agent, modèle, dossier et branche à gauche ; permission à droite si la place le permet.
fn ligne_entete(config: &GlobalConfig, agent: Option<&str>, width: usize) -> LigneStylee {
    let cfg = config.read();
    let nom = agent.map(nom_affiche_agent).unwrap_or("sans agent");
    let etiquette = format!(" {} ", nom.to_uppercase());
    let modele = format!(" {}", cfg.current_model().id());
    let niveau = cfg.perm_level().to_string();
    let outils = cfg.agent.as_ref().and_then(|agent| agent.use_tools());
    drop(cfg);
    // Un agent sans outil d’écriture reste en lecture seule, quel que soit le niveau `.perm`.
    let niveau = if outils.as_deref().is_some_and(outils_en_lecture) { "r--".to_string() } else { niveau };
    let (clair, teinte_perm) = permission_en_clair(&niveau);
    let mut droite = format!("{clair} ({niveau}) ");
    if width < 90 {
        droite = format!("{niveau} ");
    }
    let mut lieu = format!("  {}", dossier_court());
    if let Some(branche) = branche_git() {
        lieu.push_str(&format!(" ({branche})"));
    }
    let style_agent = couleur(couleur_agent(agent)).add_modifier(Modifier::REVERSED | Modifier::BOLD);
    let etiquette = abreger(&etiquette, width);
    let mut place = width.saturating_sub(largeur_texte(&etiquette) + largeur_texte(&droite) + 1);
    let modele = abreger(&modele, place);
    place -= largeur_texte(&modele);
    let lieu = abreger(&lieu, place);
    place -= largeur_texte(&lieu);
    vec![
        (etiquette, style_agent),
        (modele, Style::default().add_modifier(Modifier::BOLD)),
        (lieu, couleur(Color::DarkGray)),
        (" ".repeat(place + 1), Style::default()),
        (droite, couleur(teinte_perm)),
    ]
}

/// Pied : raccourcis utiles dans l’état présent à gauche, contexte et débit à droite.
fn ligne_pied(config: &GlobalConfig, vue: Vue, saisie_remplie: bool, width: usize) -> LigneStylee {
    let position = format!("↑↓ choisir ({}/{})", vue.menu_sel + 1, vue.menu.len());
    let raccourcis: &[&str] = if vue.occupe.is_some() {
        &["Échap interrompre", "PgUp/PgDn défiler"]
    } else if !vue.menu.is_empty() {
        &[&position, "Entrée lancer", "Tab compléter", "Échap fermer"]
    } else if saisie_remplie {
        &["Entrée envoyer", "Alt+Entrée ligne", "Échap effacer"]
    } else {
        &["Tab agent", "Ctrl+P commandes", "Ctrl+T session", "Ctrl+B panneau", "Échap×2 quitter"]
    };
    let mut mesures = vec![];
    if let Some(session) = config.read().session.as_ref() {
        let (tokens, pourcent) = session.tokens_usage();
        if pourcent > 0.0 {
            mesures.push(format!("contexte {} %", pourcent.ceil()));
        } else if tokens > 0 {
            mesures.push(format!("{tokens} tokens"));
        }
    }
    if let Some(debit) = crate::client::DEBIT_DERNIER.lock().ok().and_then(|d| *d) {
        mesures.push(format!("≈ {debit:.0} tok/s"));
    }
    let droite = mesures.join(" · ");
    let place = width.saturating_sub(largeur_texte(&droite) + 2);
    let mut gauche = String::from(" ");
    for raccourci in raccourcis {
        let ajout = if gauche.len() > 1 { format!("  ·  {raccourci}") } else { raccourci.to_string() };
        if largeur_texte(&gauche) + largeur_texte(&ajout) > place {
            break;
        }
        gauche.push_str(&ajout);
    }
    let vide = place.saturating_sub(largeur_texte(&gauche)) + 1;
    vec![(format!("{gauche}{}{droite}", " ".repeat(vide)), couleur(Color::DarkGray))]
}

/// Ligne d’activité pendant une génération.
fn texte_activite(duree: Duration, interruption: bool) -> String {
    const IMAGES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let image = IMAGES[(duree.as_millis() / 80) as usize % IMAGES.len()];
    if interruption {
        return format!("{image} Interruption…");
    }
    let tour = super::TOUR_EN_COURS.load(Ordering::Relaxed);
    let tour = if tour > 1 { format!(" · tour {tour}/{}", super::TOURS_OUTILS_MAX) } else { String::new() };
    format!("{image} Réflexion{tour} · {} s", duree.as_secs())
}

/// Nombre de lignes d’une page pour PgUp/PgDn, selon la hauteur du terminal.
fn page_defilement() -> usize {
    let (_, hauteur) = terminal::size().unwrap_or((80, 24));
    (hauteur as usize).saturating_sub(8).max(3)
}

/// Panneau de droite : tâches, fichiers modifiés, outils récents, sessions. Une section vide est omise.
fn lignes_panneau(config: &GlobalConfig, history: &[String], largeur: usize) -> Vec<LigneStylee> {
    let mut lignes: Vec<LigneStylee> = vec![];
    let normal = Style::default();
    let mut section = |titre: String, contenu: Vec<(String, Style)>| {
        if contenu.is_empty() {
            return;
        }
        if !lignes.is_empty() {
            lignes.push(vec![]);
        }
        let style = couleur(Color::Cyan).add_modifier(Modifier::BOLD);
        lignes.push(vec![(abreger(&format!(" {titre}"), largeur), style)]);
        lignes.extend(
            contenu.into_iter().map(|(texte, style)| vec![(abreger(&format!(" {texte}"), largeur), style)]),
        );
    };

    let (fait, total) = crate::todo::avancement();
    let taches = crate::todo::taches()
        .into_iter()
        .map(|tache| match tache.etat {
            crate::todo::Etat::Fait => (format!("✓ {}", tache.texte), couleur(Color::DarkGray)),
            crate::todo::Etat::EnCours => (format!("▸ {}", tache.texte), couleur(Color::Yellow)),
            crate::todo::Etat::AFaire => (format!("· {}", tache.texte), normal),
        })
        .collect();
    section(format!("Tâches {fait}/{total}"), taches);
    section(
        "Fichiers modifiés".into(),
        fichiers_modifies(history).into_iter().map(|f| (f, couleur(Color::Green))).collect(),
    );
    section("Outils récents".into(), outils_recents(history));

    let cfg = config.read();
    let rag_actif = cfg.rag.as_ref().map(|rag| rag.name().to_string());
    let session_active = cfg.session.as_ref().map(|session| session.name().to_string());
    drop(cfg);
    let marquer = |actif: bool, texte: String| {
        if actif {
            (format!("● {texte}"), couleur(Color::Green))
        } else {
            (format!("  {texte}"), normal)
        }
    };
    let rags = Config::list_rags();
    section("RAG".into(), rags.into_iter().map(|r| marquer(rag_actif.as_ref() == Some(&r), r)).collect());
    let sessions = tui_session_names(config);
    section(
        "Sessions (Alt+numéro)".into(),
        sessions
            .into_iter()
            .take(9)
            .enumerate()
            .map(|(i, nom)| marquer(session_active.as_ref() == Some(&nom), format!("{} {nom}", i + 1)))
            .collect(),
    );
    lignes
}

/// Derniers fichiers écrits par l’agent, chacun une seule fois avec son dernier bilan.
fn fichiers_modifies(history: &[String]) -> Vec<String> {
    let mut fichiers: Vec<&str> = vec![];
    for fichier in history.iter().filter_map(|l| l.strip_prefix("✓ Fichier modifié : ")) {
        let chemin = |texte: &str| texte.rsplit_once(" (").map_or(texte, |(chemin, _)| chemin).to_string();
        fichiers.retain(|autre| chemin(autre) != chemin(fichier));
        fichiers.push(fichier);
    }
    let debut = fichiers.len().saturating_sub(8);
    fichiers[debut..].iter().map(|f| f.to_string()).collect()
}

fn outils_recents(history: &[String]) -> Vec<(String, Style)> {
    let outils: Vec<&str> = history
        .iter()
        .filter(|l| l.starts_with('['))
        .filter_map(|l| l.split_once("] ⚙ ").map(|(_, appel)| appel))
        .collect();
    let debut = outils.len().saturating_sub(6);
    outils[debut..]
        .iter()
        .map(|appel| {
            let echec = appel.contains(" — ✗ ") || (appel.contains(" → code ") && !appel.ends_with(" → code 0"));
            if echec {
                (format!("✗ {appel}"), couleur(Color::Red))
            } else {
                (appel.to_string(), couleur(Color::DarkGray))
            }
        })
        .collect()
}

/// Molette, barre de défilement et sélection de texte ; renvoie un message à afficher, s’il y en a un.
fn traiter_souris(souris: MouseEvent, defilement: &mut Defilement) -> Option<String> {
    match souris.kind {
        MouseEventKind::ScrollUp => defilement.monter(3),
        MouseEventKind::ScrollDown => defilement.descendre(3),
        MouseEventKind::Down(MouseButton::Left) => {
            if defilement.sur_barre(souris.column, souris.row) {
                defilement.glisse_barre = true;
                defilement.positionner_par_souris(souris.row);
            } else {
                defilement.glisse_barre = false;
                selection::debut(souris.column, souris.row);
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if defilement.glisse_barre {
                defilement.positionner_par_souris(souris.row);
            } else {
                selection::glisser(souris.column, souris.row);
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if defilement.glisse_barre {
                defilement.glisse_barre = false;
                return None;
            }
            let texte = selection::terminer()?;
            return Some(match crate::utils::set_text(&texte) {
                Ok(()) => format!("✓ {} caractères copiés", texte.chars().count()),
                Err(err) => format!("Copie impossible : {err:#}"),
            });
        }
        _ => {}
    }
    None
}

/// Touches de défilement, communes à l’attente et à la génération.
fn touche_defilement(touche: &event::KeyEvent, saisie_vide: bool, defilement: &mut Defilement) -> bool {
    match touche.code {
        KeyCode::PageUp => defilement.monter(page_defilement()),
        KeyCode::PageDown => defilement.descendre(page_defilement()),
        KeyCode::Up if touche.modifiers.contains(KeyModifiers::SHIFT) => defilement.monter(1),
        KeyCode::Down if touche.modifiers.contains(KeyModifiers::SHIFT) => defilement.descendre(1),
        KeyCode::Home if saisie_vide => defilement.monter(usize::MAX / 2),
        KeyCode::End if saisie_vide || defilement.lignes > 0 => defilement.bas(),
        _ => return false,
    }
    true
}

/// Clavier et souris pendant une génération : interrompre, défiler, préparer la demande suivante.
fn lire_pendant_generation(
    saisie: &mut Saisie,
    defilement: &mut Defilement,
    avis: &mut Option<String>,
    abort_signal: &AbortSignal,
) -> Result<()> {
    if super::dialogue::OUVERT.load(Ordering::Relaxed) {
        return Ok(());
    }
    while event::poll(Duration::ZERO)? {
        match event::read()? {
            Event::Mouse(souris) => {
                if let Some(message) = traiter_souris(souris, defilement) {
                    *avis = Some(message);
                }
            }
            Event::Paste(texte) => saisie.inserer(&texte),
            Event::Key(touche) if touche.kind != KeyEventKind::Release => {
                *avis = None;
                let ctrl_c = touche.code == KeyCode::Char('c') && touche.modifiers.contains(KeyModifiers::CONTROL);
                if touche.code == KeyCode::Esc || ctrl_c {
                    abort_signal.set_ctrlc();
                    crate::function::interrompre_commandes();
                } else if touche.code == KeyCode::Enter && touche.modifiers.is_empty() {
                    *avis = Some("Réponse en cours : votre texte est gardé, envoyez-le ensuite".into());
                } else if !touche_defilement(&touche, saisie.est_vide(), defilement) {
                    saisie.touche(&touche);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

async fn switch_by_digit(config: &GlobalConfig, digit: char, history: &mut Vec<String>) {
    let target = if digit == '0' {
        None
    } else {
        tui_session_names(config).get((digit as usize) - ('1' as usize)).cloned()
    };
    if digit == '0' || target.is_some() {
        match switch_session(config, target.as_deref()).await {
            Ok(seeded) => {
                *history = seeded;
            }
            Err(err) => history.push(format!("Erreur : {err:#}")),
        }
    } else {
        history.push("Erreur : aucune session à ce numéro (liste dans le panneau, Ctrl+B).".into());
    }
}

/// Agents parcourus par la touche Tab (saisie vide). `code` s’affiche « build ».
const CYCLE_AGENTS: [&str; 3] = ["code", "plan", "analyst"];

fn nom_affiche_agent(nom: &str) -> &str {
    match nom {
        "code" => "build",
        autre => autre,
    }
}

/// Lance une commande tapée avec `!` : sa sortie s’affiche au fil de l’eau, Échap l’interrompt.
async fn suivre_commande(
    tui: &mut Tui,
    config: &GlobalConfig,
    saisie: &mut Saisie,
    history: &mut Vec<String>,
    commande: &str,
    abort_signal: &AbortSignal,
) -> Result<()> {
    crate::function::reinitialiser_interruption();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let a_lancer = commande.to_string();
    let mut tache = tokio::task::spawn_blocking(move || crate::function::executer_commande_avec_flux(&a_lancer, Some(tx)));
    history.push("┌ sortie".to_string());
    let mut image = tokio::time::interval(Duration::from_millis(80));
    image.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let debut = Instant::now();
    let mut avis: Option<String> = None;
    let resultat = loop {
        tokio::select! {
            res = &mut tache => break res,
            Some(ligne) = rx.recv() => history.push(format!("│ {ligne}")),
            _ = image.tick() => {
                lire_pendant_generation(saisie, &mut tui.defilement, &mut avis, abort_signal)?;
                let occupe = format!("Commande · {} s · Échap interrompt", debut.elapsed().as_secs());
                let vue = Vue { occupe: Some(&occupe), avis: avis.as_deref(), ..Default::default() };
                if !super::dialogue::OUVERT.load(Ordering::Relaxed) {
                    tui.draw(config, &history[..], saisie, vue)?;
                }
            }
        }
    };
    while let Ok(ligne) = rx.try_recv() {
        history.push(format!("│ {ligne}"));
    }
    match resultat {
        Ok(Ok(valeur)) => history.push(format!("└ code {}", valeur["code"].as_i64().unwrap_or(-1))),
        Ok(Err(err)) => history.push(format!("Erreur : {err:#}")),
        Err(err) => history.push(format!("Erreur : {err}")),
    }
    Ok(())
}

/// Copie la dernière réponse dans le presse-papiers (commande `.copy` du TUI).
fn copier_derniere_reponse(config: &GlobalConfig) -> String {
    let reponse = config
        .read()
        .last_message
        .as_ref()
        .map(|v| v.output.clone())
        .filter(|texte| !texte.is_empty());
    match reponse {
        None => "Aucune réponse à copier.".to_string(),
        Some(texte) => match crate::utils::set_text(&texte) {
            Ok(()) => "✓ Dernière réponse copiée dans le presse-papiers.".to_string(),
            Err(err) => format!("Erreur : {err:#}"),
        },
    }
}

/// Agent qui suit `actuel` dans le cycle ; le premier si aucun agent n’est actif.
fn agent_suivant(actuel: Option<&str>) -> &'static str {
    match actuel.and_then(|nom| CYCLE_AGENTS.iter().position(|candidat| *candidat == nom)) {
        Some(position) => CYCLE_AGENTS[(position + 1) % CYCLE_AGENTS.len()],
        None => CYCLE_AGENTS[0],
    }
}

/// Passe à l’agent suivant du cycle. Une conversation en cours suit l’agent ; sans conversation, l’agent repart de zéro.
async fn cycle_agent(config: &GlobalConfig, history: &mut Vec<String>, abort_signal: &AbortSignal) {
    let actuel = config.read().agent.as_ref().map(|agent| agent.name().to_string());
    let suivant = agent_suivant(actuel.as_deref());
    let note_relais = match std::env::current_dir().ok() {
        Some(dossier) => {
            let mut transmis = vec![];
            if matches!(suivant, "code" | "plan") && crate::citations::a_rapport_pour(&dossier) {
                transmis.push("rapport d’analyse");
            }
            if suivant == "code" && crate::citations::a_plan_pour(&dossier) {
                transmis.push("plan actif");
            }
            if transmis.is_empty() {
                String::new()
            } else {
                format!(" · {} transmis", transmis.join(" et "))
            }
        }
        None => String::new(),
    };
    let conversation = config.read().session.is_some();
    if actuel.is_some() && conversation {
        match crate::config::Agent::init(config, suivant, abort_signal.clone()).await {
            Ok(agent) => match config.write().changer_agent_en_gardant_session(agent) {
                Ok(()) => history.push(format!(
                    "Agent actif : {} · conversation conservée{note_relais}",
                    nom_affiche_agent(suivant)
                )),
                Err(err) => history.push(format!("Erreur : {err:#}")),
            },
            Err(err) => history.push(format!("Erreur : {err:#}")),
        }
        return;
    }
    if actuel.is_some() {
        if let Err(err) = config.write().exit_agent() {
            history.push(format!("Erreur : {err:#}"));
            return;
        }
    }
    match Config::use_agent(config, suivant, None, abort_signal.clone()).await {
        Ok(()) => history.push(format!("Agent actif : {}{note_relais}", nom_affiche_agent(suivant))),
        Err(err) => history.push(format!("Erreur : {err:#}")),
    }
}

pub async fn run_tui(
    config: &GlobalConfig,
    abort_signal: AbortSignal,
    intro: Vec<String>,
) -> Result<()> {
    let mut tui = Tui::enter()?;
    let mut history: Vec<String> = intro;
    let mut souris_active = true;
    history.extend(seed_history(config));
    let mut saisie = Saisie::default();
    for demande in history.iter().filter_map(|ligne| ligne.strip_prefix("vous> ")) {
        saisie.memoriser(demande);
    }
    let mut avis: Option<String> = None;
    // Moment du dernier Échap : un second quitte ; un chiffre reçu aussitôt est un Alt+chiffre en deux temps.
    let mut dernier_echap: Option<Instant> = None;
    let mut completer = super::completer::ReplCompleter::new(config);
    let mut menu_sel: usize = 0;
    let mut last_input = String::new();
    let mut menu_closed_for: Option<String> = None;
    let mut fichiers_attente: Vec<String> = vec![];

    let result: Result<()> = async {
        loop {
            if last_input != saisie.texte() {
                menu_sel = 0;
                last_input = saisie.texte().to_string();
            }
            let menu = if menu_closed_for.as_deref() == Some(saisie.texte()) {
                vec![]
            } else {
                menu_entries(&mut completer, saisie.texte())
            };
            if menu_sel >= menu.len() {
                menu_sel = 0;
            }
            tui.draw(config, &history, &saisie, Vue { menu: &menu, menu_sel, occupe: None, avis: avis.as_deref() })?;
            let key = match event::read()? {
                Event::Key(key) => key,
                Event::Mouse(souris) => {
                    if let Some(message) = traiter_souris(souris, &mut tui.defilement) {
                        avis = Some(message);
                    }
                    continue;
                }
                // Texte collé ou dicté (Hex) : inséré dans la saisie, sans l’envoyer.
                Event::Paste(texte) => {
                    saisie.inserer(&texte);
                    continue;
                }
                _ => continue,
            };
            if key.kind == KeyEventKind::Release {
                continue;
            }
            avis = None;
            let echap_precedent = dernier_echap.take();
            if !menu.is_empty() {
                let est_mention = menu[menu_sel].0.starts_with('@');
                match key.code {
                    KeyCode::Up => {
                        menu_sel = (menu_sel + menu.len() - 1) % menu.len();
                        continue;
                    }
                    KeyCode::Down => {
                        menu_sel = (menu_sel + 1) % menu.len();
                        continue;
                    }
                    KeyCode::Tab => {
                        if est_mention {
                            let nouveau = remplacer_mention_arobase(saisie.texte(), &menu[menu_sel].0);
                            saisie.definir(nouveau);
                        } else {
                            saisie.definir(format!("{} ", menu[menu_sel].0));
                        }
                        continue;
                    }
                    KeyCode::Esc => {
                        menu_closed_for = Some(saisie.texte().to_string());
                        continue;
                    }
                    KeyCode::Enter if key.modifiers.is_empty() => {
                        if est_mention {
                            let nouveau = remplacer_mention_arobase(saisie.texte(), &menu[menu_sel].0);
                            saisie.definir(nouveau);
                            continue;
                        }
                        saisie.definir(menu[menu_sel].0.clone());
                    }
                    _ => {}
                }
            }
            if touche_defilement(&key, saisie.est_vide(), &mut tui.defilement) {
                continue;
            }
            let ctrl = key.modifiers == KeyModifiers::CONTROL;
            match key.code {
                // Échap et Ctrl+C reculent d’un cran : effacer, revenir en bas, puis quitter à la seconde fois.
                KeyCode::Esc | KeyCode::Char('c') if key.code == KeyCode::Esc || ctrl => {
                    if !saisie.est_vide() {
                        saisie.vider();
                    } else if echap_precedent.is_some() {
                        break;
                    } else if tui.defilement.lignes > 0 {
                        tui.defilement.bas();
                    } else {
                        dernier_echap = Some(Instant::now());
                        avis = Some("Encore une fois pour quitter".into());
                    }
                }
                KeyCode::Char('d') if ctrl => break,
                KeyCode::Char('b') if ctrl => {
                    tui.panneau = !tui.panneau;
                    if terminal::size()?.0 < 100 {
                        avis = Some("Le panneau demande un terminal d’au moins 100 colonnes".into());
                    }
                }
                KeyCode::Char('t') if ctrl => {
                    tui.pause()?;
                    tui.effacer()?;
                    let default_name = format!("session-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"));
                    let chosen = inquire::Text::new("Nom de la nouvelle session :")
                        .with_initial_value(&default_name)
                        .prompt_skippable();
                    tui.resume()?;
                    match chosen {
                        Ok(Some(name)) if !name.trim().is_empty() => {
                            match switch_session(config, Some(name.trim())).await {
                                Ok(seeded) => {
                                    history = seeded;
                                    tui.defilement.bas();
                                }
                                Err(err) => history.push(format!("Erreur : {err:#}")),
                            }
                        }
                        Ok(_) => {}
                        Err(err) => history.push(format!("Erreur : {err}")),
                    }
                }
                KeyCode::Char(digit @ '0'..='9')
                    if key.modifiers == KeyModifiers::ALT
                        || echap_precedent.is_some_and(|t| t.elapsed() < Duration::from_millis(100)) =>
                {
                    switch_by_digit(config, digit, &mut history).await;
                    tui.defilement.bas();
                }
                // La palette est le menu des commandes : même liste, même filtre, sans quitter l’écran.
                KeyCode::Char('p') if ctrl => {
                    menu_closed_for = None;
                    saisie.definir(".");
                }
                KeyCode::Tab if saisie.est_vide() => {
                    tui.pause()?;
                    cycle_agent(config, &mut history, &abort_signal).await;
                    tui.resume()?;
                }
                KeyCode::Tab if saisie.texte().starts_with('.') => {
                    let mut texte = saisie.texte().to_string();
                    if let Some(suggestion) = completer.complete(&texte, texte.len()).first() {
                        texte.replace_range(suggestion.span.start..suggestion.span.end, &suggestion.value);
                        saisie.definir(texte);
                    }
                }
                KeyCode::F(2) => {
                    souris_active = !souris_active;
                    avis = Some(if souris_active {
                        execute!(stdout(), EnableMouseCapture)?;
                        "Souris gérée par aichat-code : molette, sélection et copie".into()
                    } else {
                        execute!(stdout(), DisableMouseCapture)?;
                        "Souris rendue au terminal · F2 pour revenir".into()
                    });
                }
                KeyCode::Enter if key.modifiers.is_empty() => {
                    if saisie.texte().trim().is_empty() {
                        continue;
                    }
                    tui.defilement.bas();
                    let line = saisie.prendre();
                    let line = match line.trim() {
                        "help" | "/help" => ".help".to_string(),
                        "outils" | "/tools" => ".tools".to_string(),
                        _ => line,
                    };
                    history.extend(lignes_vous(&line));
                    if let Some(commande) = line.trim().strip_prefix('!').map(str::trim).filter(|c| !c.is_empty()) {
                        // Commande tapée par l’utilisateur : lancée sans passer par le modèle.
                        suivre_commande(&mut tui, config, &mut saisie, &mut history, commande, &abort_signal).await?;
                        continue;
                    }
                    if let Some((path, infer)) = requested_directory(&line) {
                        match change_directory(path, infer) {
                            Ok(path) => {
                                history.push(format!("Dossier courant : {}", path.display()))
                            }
                            Err(err) => history.push(format!("Erreur : {err}")),
                        }
                        continue;
                    }
                    if let Some((".codefile", Some(description))) = parse_command(&line) {
                        let vue = Vue { occupe: Some("Génération des fichiers · Ctrl+C pour interrompre"), ..Default::default() };
                        tui.draw(config, &history, &saisie, vue)?;
                        tui.pause()?;
                        abort_signal.reset();
                        let result =
                            codefile_generate(config, description, abort_signal.clone()).await;
                        tui.resume()?;
                        match result {
                            Ok(report) => history.extend(report.lines().map(str::to_owned)),
                            Err(err) => history.push(format!("Erreur : {err:#}")),
                        }
                        continue;
                    }
                    let mut chemins_pour_envoi: Vec<String> = vec![];
                    let mut texte_demande = line.clone();
                    let auto_objectif = match parse_command(&line) {
                        Some((".auto", args)) => Some(args.unwrap_or("").to_string()),
                        _ => None,
                    };
                    if auto_objectif.as_deref().is_some_and(|s| s.trim().is_empty()) {
                        history.push("Utilisation : .auto <objectif>".into());
                        continue;
                    }
                    if line.trim_start().starts_with('.') {
                        let trimmed = line.trim();
                        if trimmed == ".file" || trimmed.starts_with(".file ") {
                            let arg = trimmed.strip_prefix(".file").map(str::trim).unwrap_or("");
                            if arg.is_empty() {
                                let attente = if fichiers_attente.is_empty() {
                                    String::new()
                                } else {
                                    format!("\nEn attente pour votre prochaine demande : {}", fichiers_attente.join(" "))
                                };
                                history.push(format!(
                                    "Utilisation : .file <fichier|dossier>... [-- <votre demande>]\n  • .file src              joint le dossier src pour la prochaine demande\n  • .file src -- explique  joint et envoie aussitôt\n  • .file clear            retire les fichiers en attente{attente}"
                                ));
                                continue;
                            }
                            if matches!(arg, "clear" | "vider") {
                                fichiers_attente.clear();
                                history.push("✓ Fichiers joints en attente retirés.".into());
                                continue;
                            }
                            let (chemins, question) = super::split_args_text(arg, cfg!(windows));
                            if chemins.is_empty() {
                                history.push("Erreur : indiquez au moins un fichier ou répertoire après .file".into());
                                continue;
                            }
                            if question.trim().is_empty() {
                                match crate::utils::expand_glob_paths(&chemins, true).await {
                                    Ok(resolus) => {
                                        let nb = resolus.len();
                                        fichiers_attente.extend(chemins.clone());
                                        history.push(format!(
                                            "📎 {nb} fichier(s) joint(s) depuis « {} » — tapez votre demande puis Entrée (.file clear pour retirer).",
                                            chemins.join(" ")
                                        ));
                                    }
                                    Err(err) => history.push(format!("Erreur : {err:#}")),
                                }
                                continue;
                            }
                            // `.file <chemins> -- <question>` : envoi direct dans le TUI sans quitter l'écran !
                            chemins_pour_envoi = std::mem::take(&mut fichiers_attente);
                            chemins_pour_envoi.extend(chemins);
                            texte_demande = question.to_string();
                        }
                    }
                    if auto_objectif.is_none() && chemins_pour_envoi.is_empty() && line.trim_start().starts_with('.') {
                        // Commande REPL : .help/.perm/.info s’affichent dans l’historique du TUI,
                        // les autres (sélecteurs…) s’exécutent hors plein écran.
                        let trimmed = line.trim();
                        let captured: Option<String> = match trimmed {
                            ".tui" => {
                                Some("Vous êtes déjà dans le TUI. Échap revient au REPL.".into())
                            }
                            ".help" => {
                                let text = super::dump_repl_help_text(config);
                                tui.defilement.depuis = Some(history.len());
                                history.extend(text.lines().map(str::to_owned));
                                continue;
                            }
                            ".tools" => Some(super::tools_help(config)),
                            ".models" => Some(super::models_text(config)),
                            _ if trimmed == ".model" || trimmed.starts_with(".model ") => {
                                // Dans le TUI, pas de sélecteur hors écran : liste et changement restent ici.
                                let nom = trimmed.strip_prefix(".model").map(str::trim).filter(|v| !v.is_empty());
                                if nom.is_none() {
                                    // Sans argument : la fenêtre est effacée, puis la liste s'affiche seule.
                                    let texte = format!(
                                        "Modèles (● actif) — tapez .model <nom> pour changer\n{}",
                                        super::models_text(config)
                                    );
                                    history.clear();
                                    history.extend(texte.lines().map(str::to_owned));
                                    tui.defilement.depuis = Some(0);
                                    continue;
                                }
                                Some(match nom {
                                    None => String::new(),
                                    Some(nom) => match config.write().set_model(nom) {
                                        Ok(()) => format!("Modèle actif : {}", config.read().current_model().id()),
                                        Err(err) => format!("Erreur : {err:#}"),
                                    },
                                })
                            }
                            _ if trimmed == ".mcp" || trimmed.starts_with(".mcp ") => {
                                let args = trimmed.strip_prefix(".mcp").map(str::trim).filter(|v| !v.is_empty());
                                Some(match crate::mcp::texte_commande(config, args) {
                                    Ok(texte) => texte,
                                    Err(err) => format!("Erreur : {err:#}"),
                                })
                            }
                            ".perm" => Some(config.read().perm_info()),
                            _ if trimmed == ".undo" || trimmed.starts_with(".undo ") => {
                                let args = trimmed.strip_prefix(".undo").map(str::trim).filter(|v| !v.is_empty());
                                Some(crate::snapshot::texte_commande(args))
                            }
                            ".todo" => Some(crate::todo::texte()),
                            ".contexte" => Some(match crate::contexte::texte(config) {
                                Ok(texte) => texte,
                                Err(err) => format!("Erreur : {err:#}"),
                            }),
                            _ if trimmed == ".memoire" || trimmed.starts_with(".memoire ") => {
                                let args = trimmed.strip_prefix(".memoire").map(str::trim).filter(|v| !v.is_empty());
                                Some(crate::memoire::texte_commande(args))
                            }
                            _ if trimmed == ".plan" || trimmed.starts_with(".plan ") => {
                                let args = trimmed.strip_prefix(".plan").map(str::trim).filter(|v| !v.is_empty());
                                let dossier = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                                Some(crate::citations::texte_commande_plan(args, &dossier))
                            }
                            ".diff" => Some(crate::snapshot::diff_depot()),
                            _ if trimmed == ".check" || trimmed.starts_with(".check ") => {
                                let args = trimmed.strip_prefix(".check").map(str::trim).filter(|v| !v.is_empty());
                                Some(crate::check::texte_commande(args))
                            }
                            ".copy" => Some(copier_derniere_reponse(config)),
                            ".info" => config.read().sysinfo().ok(),
                            ".info session" => config.read().session_info().ok(),
                            ".info rag" => config.read().rag_info().ok(),
                            ".info agent" => config.read().agent_info().ok(),
                            _ => None,
                        };
                        if let Some(text) = captured {
                            tui.defilement.depuis = Some(history.len());
                            for text_line in text.lines() {
                                history.push(text_line.to_string());
                            }
                            continue;
                        }
                        tui.pause()?;
                        tui.effacer()?;
                        abort_signal.reset();
                        let before_session = config
                            .read()
                            .session
                            .as_ref()
                            .map(|session| session.name().to_string());
                        let result = run_repl_command(config, abort_signal.clone(), &line).await;
                        tui.resume()?;
                        match result {
                            Ok(true) => break,
                            Ok(false) => {
                                let after_session = config
                                    .read()
                                    .session
                                    .as_ref()
                                    .map(|session| session.name().to_string());
                                if after_session != before_session {
                                    history = seed_history(config);
                                    tui.defilement.bas();
                                }
                            }
                            Err(err) => history.push(format!("Erreur : {err}")),
                        }
                        continue;
                    }
                    abort_signal.reset();
                    crate::function::reinitialiser_interruption();
                    let dossier_courant = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                    let (texte_envoye, joints) =
                        enrichir_mentions_arobase(config, &texte_demande, &dossier_courant);
                    history.extend(joints);
                    if auto_objectif.is_none() && chemins_pour_envoi.is_empty() && !fichiers_attente.is_empty() {
                        chemins_pour_envoi = std::mem::take(&mut fichiers_attente);
                    }
                    let input_obj = if chemins_pour_envoi.is_empty() {
                        Input::from_str(config, &texte_envoye, None)
                    } else {
                        history.push(format!(
                            "📎 Chargement de « {} »…",
                            chemins_pour_envoi.join(" ")
                        ));
                        match Input::from_files(config, &texte_envoye, chemins_pour_envoi, None).await {
                            Ok(inp) => inp,
                            Err(err) => {
                                history.push(format!("Erreur : {err:#}"));
                                continue;
                            }
                        }
                    };
                    let streamed = input_obj.stream();
                    let (progres_tx, mut progres_rx) = tokio::sync::mpsc::unbounded_channel::<Progres>();
                    crate::utils::SPINNER_MUET.store(true, Ordering::Relaxed);
                    let mut live: Option<String> = None;
                    let debut = Instant::now();
                    let result = {
                        let appel = async {
                            match auto_objectif.as_deref() {
                                Some(objectif) => super::lancer_auto(config, abort_signal.clone(), objectif, Some(progres_tx)).await,
                                None => super::ask_avec_progres(config, abort_signal.clone(), input_obj, true, false, Some(progres_tx)).await,
                            }
                        };
                        tokio::pin!(appel);
                        let mut image = tokio::time::interval(Duration::from_millis(80));
                        image.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        loop {
                            tokio::select! {
                                res = &mut appel => break res,
                                Some(evt) = progres_rx.recv() => {
                                    appliquer_progres(&mut history, &mut live, evt);
                                    while let Ok(suite) = progres_rx.try_recv() {
                                        appliquer_progres(&mut history, &mut live, suite);
                                    }
                                }
                                _ = image.tick() => {
                                    lire_pendant_generation(&mut saisie, &mut tui.defilement, &mut avis, &abort_signal)?;
                                    let vue = Vue {
                                        occupe: Some(&texte_activite(debut.elapsed(), abort_signal.aborted())),
                                        avis: avis.as_deref(),
                                        ..Default::default()
                                    };
                                    if !super::dialogue::OUVERT.load(Ordering::Relaxed) {
                                        tui.draw(config, &vue_avec_direct(&history, &live), &saisie, vue)?;
                                    }
                                }
                            }
                        }
                    };
                    crate::utils::SPINNER_MUET.store(false, Ordering::Relaxed);
                    while let Ok(suite) = progres_rx.try_recv() {
                        appliquer_progres(&mut history, &mut live, suite);
                    }
                    // Un outil externe a pu écrire sur l’écran : tout est redessiné.
                    A_REDESSINER.store(true, Ordering::Relaxed);
                    if result.is_ok()
                        && config
                            .read()
                            .agent
                            .as_ref()
                            .is_some_and(|a| matches!(a.name(), "analyst" | "plan"))
                    {
                        let reponse = config.read().last_message.as_ref().map(|m| m.output.clone());
                        if let (Some(reponse), Ok(dossier)) = (reponse, std::env::current_dir()) {
                            history.extend(crate::citations::rapport(&reponse, &dossier));
                        }
                    }
                    match result {
                        Ok(_) if streamed || auto_objectif.is_some() => {}
                        Ok(_) => {
                            if let Some(last) = config.read().last_message.clone() {
                                let reponse = crate::utils::strip_think_tag(&last.output);
                                let reponse = reponse.trim_start();
                                if !reponse.is_empty() {
                                    let mut lignes = mise_en_forme_reponse(reponse);
                                    if let Some(premiere) = lignes.first_mut() {
                                        *premiere = format!("aichat> {premiere}");
                                    }
                                    history.extend(lignes);
                                }
                            }
                        }
                        Err(err) => history.push(format!("Erreur : {err}")),
                    }
                }
                _ => {
                    if saisie.touche(&key) && matches!(key.code, KeyCode::Up | KeyCode::Down) {
                        // Une commande rappelée ne doit pas ouvrir le menu, qui capterait les flèches.
                        menu_closed_for = Some(saisie.texte().to_string());
                    }
                }
            }
        }
        Ok(())
    }
    .await;
    let _ = tui.leave();
    result
}

fn requested_directory(line: &str) -> Option<(&str, bool)> {
    if let Some((".cd", args)) = parse_command(line) {
        return Some((args.unwrap_or_default(), false));
    }
    [
        "passe dans le répertoire ",
        "passe dans le repertoire ",
        "va dans le dossier ",
    ]
    .into_iter()
    .find_map(|prefix| line.trim().strip_prefix(prefix))
    .map(|path| {
        (
            path.strip_prefix("de la ")
                .or_else(|| path.strip_prefix("du "))
                .unwrap_or(path),
            true,
        )
    })
}

pub(super) fn change_directory(value: &str, infer: bool) -> Result<PathBuf> {
    let value = value.trim().trim_matches(['"', '\'', '`']);
    if value.is_empty() {
        bail!("Utilisation : .cd <chemin>");
    }
    let mut path = PathBuf::from(crate::utils::resolve_home_dir(value));
    if infer && !path.exists() && Path::new(value).components().count() == 1 {
        let mut matches = std::fs::read_dir(".")?
            .filter_map(Result::ok)
            .filter(|entry| {
                entry.file_name().to_string_lossy().starts_with(value) && entry.path().is_dir()
            });
        if let Some(entry) = matches.next() {
            if matches.next().is_some() {
                bail!("Plusieurs dossiers correspondent. Indiquez le chemin exact avec .cd.");
            }
            path = entry.path();
        }
    }
    std::env::set_current_dir(&path)
        .with_context(|| format!("Impossible d’ouvrir '{}'", path.display()))?;
    Ok(std::env::current_dir()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presentation_respects_terminal_width_and_filters_controls() {
        assert_eq!(abreger("bonjour", 0), "");
        assert_eq!(abreger("été", 2), "é…");
        assert_eq!(abreger("été", 3), "été");
        assert_eq!(wrap_line("ab界c", 4), vec!["ab界", "c"]);
        assert_eq!(wrap_line("a\u{1b}b", 10), vec!["ab"]);
    }

    #[test]
    fn answer_code_blocks_are_framed() {
        let lignes = mise_en_forme_reponse("Voici :\n```rust\nfn main() {}\n```\nFin");
        assert_eq!(lignes, vec!["Voici :", "┌ code rust", "│ fn main() {}", "└", "Fin"]);
    }

    #[test]
    fn le_panneau_resume_outils_et_fichiers() {
        let history: Vec<String> = [
            "vous> corrige",
            "[1/40 · /tmp/p] ⚙ fs_edit a.rs → ok",
            "✓ Fichier modifié : a.rs (+1 −1)",
            "[2/40 · /tmp/p] ⚙ cmd_run cargo test → code 1",
            "✓ Fichier modifié : b.rs",
            "✓ Fichier modifié : a.rs (+4 −2)",
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(fichiers_modifies(&history), vec!["b.rs", "a.rs (+4 −2)"]);
        let outils = outils_recents(&history);
        assert_eq!(outils[0].0, "fs_edit a.rs → ok");
        assert_eq!(outils[1].0, "✗ cmd_run cargo test → code 1");
    }

    #[test]
    fn la_vue_reste_fixe_quand_du_texte_arrive() {
        let mut d = Defilement::default();
        assert_eq!(d.cadrer(80, 100, 20), (80, 100));
        d.monter(30);
        assert_eq!(d.cadrer(80, 100, 20), (50, 70));
        assert_eq!(d.cadrer(80, 110, 20), (50, 70));
        d.monter(usize::MAX);
        assert_eq!(d.cadrer(80, 110, 20), (0, 20));
        d.bas();
        assert_eq!(d.cadrer(80, 120, 20), (100, 120));
    }

    #[test]
    fn un_agent_de_lecture_est_annonce_comme_tel() {
        assert!(outils_en_lecture("fs_read,fs_list"));
        assert!(!outils_en_lecture("all"));
        assert!(!outils_en_lecture("fs_read, cmd_run"));
    }

    #[test]
    fn une_demande_sur_plusieurs_lignes_garde_son_auteur() {
        assert_eq!(lignes_vous("a\nb"), vec!["vous> a", "vous> b"]);
    }

    #[test]
    fn mentions_arobase_autocompletion_et_expansion_plage() {
        use parking_lot::RwLock;
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!("aichat-arobase-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/moteur.rs"), "un\ndeux\ntrois\nquatre\n").unwrap();

        assert_eq!(dernier_mot_arobase("explique @src/mo"), Some((9, "src/mo")));
        assert_eq!(dernier_mot_arobase("email a@b.fr"), None);
        assert_eq!(
            remplacer_mention_arobase("explique @src/mo", "@src/moteur.rs"),
            "explique @src/moteur.rs "
        );
        let suggestions = completer_fichiers_arobase(&dir, "mot");
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].0, "@src/moteur.rs");

        let mut cfg = Config::default();
        cfg.perm_level = "rwx-".to_string();
        let config: GlobalConfig = Arc::new(RwLock::new(cfg));
        let (enrichi, joints) =
            enrichir_mentions_arobase(&config, "Regarde @src/moteur.rs:2-3 et @src et @../secret", &dir);
        assert_eq!(
            joints,
            vec![
                "📎 joint : src/moteur.rs (lignes 2-3)",
                "📎 joint : répertoire src (1 fichier(s) listés)"
            ]
        );
        assert!(enrichi.contains("2: deux\n3: trois"), "{enrichi}");
        assert!(enrichi.contains("Répertoire joint : src"), "{enrichi}");
        assert!(!enrichi.contains("1: un"), "{enrichi}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn barre_de_defilement_verticale_rendue_et_cliquable() {
        use parking_lot::RwLock;
        use ratatui::backend::TestBackend;
        use std::sync::Arc;

        let config: GlobalConfig = Arc::new(RwLock::new(Config::default()));
        let history: Vec<String> = (1..=60).map(|i| format!("ligne de conversation {i}")).collect();
        let saisie = Saisie::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        let mut defilement = Defilement::default();
        terminal
            .draw(|frame| {
                render(frame, &config, &history, &saisie, &mut defilement, false, Vue::default());
            })
            .unwrap();
        let (bx, by, bh, max_scroll) = defilement.barre.expect("barre attendue en 80x20");
        assert_eq!(bx, 79);
        assert!(max_scroll > 20);

        let buf = terminal.backend().buffer();
        assert_eq!(buf[(bx, by)].symbol(), "▲");
        assert_eq!(buf[(bx, by + bh - 1)].symbol(), "▼");

        // Un clic en haut de la barre remonte tout en haut de l'historique ; en bas revient à 0.
        defilement.positionner_par_souris(by);
        assert_eq!(defilement.lignes, max_scroll);
        defilement.positionner_par_souris(by + bh - 1);
        assert_eq!(defilement.lignes, 0);
    }

    #[test]
    fn rendu_ratatui_toutes_tailles_et_contenus_sans_panique() {
        use parking_lot::RwLock;
        use ratatui::backend::TestBackend;
        use std::sync::Arc;

        let config: GlobalConfig = Arc::new(RwLock::new(Config::default()));
        let history: Vec<String> = [
            "vous> Analyse le projet",
            "⏳ Réflexion… (tour 1/40)",
            "🧠 Raisonnement",
            "▏ Lecture de src/main.rs",
            "[1/40 · /projet] ⚙ fs_read src/main.rs → 42 lignes",
            "┌ sortie · cargo test",
            "│ test ok",
            "└ code 0",
            "✓ Fichier modifié : src/main.rs (+2 −1)",
            "  + fn nouveau() {}",
            "  - fn ancien() {}",
            "aichat> # Bilan",
            "- Point vérifié dans src/main.rs:10",
            "┌ code rust",
            "│ fn main() {}",
            "└",
            "Erreur : démonstration",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let mut saisie = Saisie::default();
        saisie.inserer("ligne une\nligne deux");
        let menu = vec![
            (".help".to_string(), "Afficher l’aide".to_string()),
            (".models".to_string(), "Lister les modèles".to_string()),
        ];

        for (largeur, hauteur) in [(18u16, 8u16), (20, 10), (48, 14), (80, 24), (115, 34), (160, 50)] {
            for panneau in [false, true] {
                let mut terminal = Terminal::new(TestBackend::new(largeur, hauteur)).unwrap();
                let mut defilement = Defilement::default();
                terminal
                    .draw(|frame| {
                        let vue = Vue {
                            menu: &menu,
                            menu_sel: 1,
                            occupe: Some("Réponse en cours · 2 s"),
                            avis: Some("Note"),
                        };
                        render(frame, &config, &history, &saisie, &mut defilement, panneau, vue);
                    })
                    .unwrap();
                let ecran: String = terminal
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .map(|cellule| cellule.symbol())
                    .collect();
                if largeur < 20 || hauteur < 10 {
                    assert!(ecran.contains("Terminal trop peti"), "attendu avertissement en {largeur}x{hauteur}");
                } else if largeur >= 115 && hauteur >= 34 {
                    assert!(ecran.contains("ligne deux"), "saisie absente en {largeur}x{hauteur}");
                    assert!(ecran.contains(".models"), "menu absent en {largeur}x{hauteur}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests_cycle_agent {
    use super::*;

    #[test]
    fn tab_parcourt_build_plan_analyst_puis_revient_au_debut() {
        assert_eq!(agent_suivant(None), "code");
        assert_eq!(agent_suivant(Some("code")), "plan");
        assert_eq!(agent_suivant(Some("plan")), "analyst");
        assert_eq!(agent_suivant(Some("analyst")), "code");
        assert_eq!(agent_suivant(Some("autre")), "code");
        assert_eq!(nom_affiche_agent("code"), "build");
    }
}
