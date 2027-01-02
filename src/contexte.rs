//! État estimatif des messages transmis au modèle, sans exposer leur contenu.
use crate::{
    client::{Message, MessageContent, Model},
    config::{GlobalConfig, Input, RoleLike},
};
use anyhow::Result;

pub fn texte(config: &GlobalConfig) -> Result<String> {
    let input = Input::from_str(config, "", None);
    let mut messages = input.build_messages()?;
    // Utiliser les mêmes transformations que celles de l'envoi au fournisseur,
    // notamment l'élagage des anciennes sorties d'outils.
    crate::client::patch_messages(&mut messages, input.role().model());
    // L'entrée vide est créée uniquement pour construire la vue : elle ne
    // représente pas un message déjà présent dans la conversation.
    if messages.last().is_some_and(|m| m.role.is_user()
        && matches!(&m.content, MessageContent::Text(texte) if texte.is_empty()))
    {
        messages.pop();
    }
    Ok(resumer(&messages, input.role().model()))
}

fn resumer(messages: &[Message], modele: &Model) -> String {
    let mut systeme = 0;
    let mut conversation = 0;
    let mut outils = 0;
    for (index, message) in messages.iter().enumerate() {
        let mut copie = message.clone();
        if index + 1 < messages.len() && copie.role.is_assistant() {
            if let MessageContent::Text(texte) = &mut copie.content {
                *texte = crate::utils::strip_think_tag(texte).to_string();
            }
        }
        let tokens = modele.messages_tokens(std::slice::from_ref(&copie));
        if matches!(message.content, MessageContent::ToolCalls(_)) || message.role == crate::client::MessageRole::Tool {
            outils += tokens;
        } else if message.role.is_system() {
            systeme += tokens;
        } else {
            conversation += tokens;
        }
    }
    let total = modele.total_tokens(messages);
    let limite = match modele.max_input_tokens() {
        Some(max) if max > 0 => format!("{max} jetons (environ {} % utilisés)", total.saturating_mul(100) / max),
        Some(_) | None => "non renseignée".to_string(),
    };
    format!(
        "Contexte estimé · modèle {}\n\
         Messages : {} · environ {total} jetons · limite : {limite}\n\
         Consignes système : ~{systeme} · conversation et pièces jointes : ~{conversation} · résultats d’outils : ~{outils}\n\
         Estimation indicative : images, déclarations d’outils et ajustements propres au fournisseur ne sont pas inclus ; les sous-totaux excluent les frais par message et la prochaine demande n’est pas comptée.",
        modele.id(), messages.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{MessageContent, MessageRole};

    #[test]
    fn rapport_separe_systeme_et_conversation_sans_afficher_contenu() {
        let messages = vec![
            Message::new(MessageRole::System, MessageContent::Text("instruction synthétique".into())),
            Message::new(MessageRole::User, MessageContent::Text("message confidentiel de test".into())),
        ];
        let texte = resumer(&messages, &Model::default());
        assert!(texte.contains("Messages : 2"));
        assert!(texte.contains("Consignes système"));
        assert!(texte.contains("Estimation indicative"));
        assert!(!texte.contains("message confidentiel"));
    }

    #[test]
    fn contexte_vide_ne_compte_pas_le_faux_message_vide() {
        let config: GlobalConfig = std::sync::Arc::new(parking_lot::RwLock::new(crate::config::Config::default()));
        let rapport = texte(&config).unwrap();
        assert!(rapport.contains("Messages : 0"), "{rapport}");
    }
}
