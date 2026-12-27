//! Which buttons spend money or delete something, told by their names.

use Risk::{Deletes, Spends};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Risk {
    Spends,
    Deletes,
}

impl Risk {
    pub fn words(self) -> &'static str {
        match self {
            Spends => "This can spend money",
            Deletes => "This deletes something",
        }
    }
}

/// How such names begin. A `$` at the end stands for the end of the name.
const FIRST: &[(Risk, &str)] = &[
    (Spends, "buy,pay,purchase,donate,order$,order now,place order,place your order,place the order,submit order,confirm order"),
    (Spends, "complete order,complete purchase,confirm purchase,confirm payment,submit payment,make payment,make a payment,send payment"),
    (Spends, "send money,transfer$,transfer money,transfer funds,withdraw,place bid,bid now,confirm booking,complete booking"),
    (Deletes, "delete,erase,wipe,empty trash,empty the trash,empty bin,empty recycle bin,move to trash,move to bin,close account"),
    (Deletes, "close my account,remove account,clear history,clear all data"),
    // French
    (Spends, "acheter,payer,régler,commander,passer la commande,passer commande,valider la commande,confirmer la commande"),
    (Spends, "valider le paiement,confirmer le paiement,confirmer l achat,faire un don"),
    (Deletes, "supprimer,effacer,vider la corbeille,mettre à la corbeille,fermer le compte"),
    // German
    (Spends, "bestellung aufgeben,zahlungspflichtig bestellen"),
    (Deletes, "papierkorb leeren,in den papierkorb"),
    // Spanish, Italian and Portuguese
    (Spends, "comprar,pagar,realizar pedido,realizar el pedido,confirmar pedido,confirmar el pedido,confirmar pago,confirmar el pago"),
    (Spends, "acquista,compra,paga,ordina,conferma ordine,conferma l ordine,finalizar compra,finalizar pedido"),
    (Deletes, "eliminar,borrar,suprimir,vaciar papelera,vaciar la papelera,elimina,cancella,svuota cestino,excluir,apagar,deletar"),
    // Arabic
    (Spends, "شراء,اشتر,اشتري,ادفع,دفع,تأكيد الطلب,تأكيد الدفع,إتمام الشراء,إتمام الطلب"),
    (Deletes, "حذف,احذف,مسح,امسح"),
    // Russian and Polish
    (Spends, "купить,оплатить,kup,zapłać,kupuję"),
    (Deletes, "удалить,usuń"),
];

/// How they end where the verb comes last.
const LAST: &[(Risk, &str)] = &[
    (Spends, "and pay,and buy,and purchase,and order,et payer,et commander,kaufen,bezahlen,jetzt bestellen,kopen,betalen,satın al,öde"),
    (Deletes, "and delete,et supprimer,löschen,verwijderen,sil"),
];

/// Parts of names in scripts that put no spaces between words.
const INSIDE: &[(Risk, &str)] = &[(Spends, "購入,注文を確定,支払,购买,支付,付款,下单,구매,결제"), (Deletes, "削除,删除,刪除,삭제")];

/// Words that can stand before the one that counts, as in "Yes, permanently delete".
const BEFORE: &str = "yes,ok,okay,i,understand,confirm,and,agree,continue,proceed,permanently,now,oui,confirmer,valider,et,définitivement,\
                      ja,jetzt,sí,si,sì,confirmar,conferma,sim,y,e,نعم";
const NEVER: &str = "not,don,nicht,niet,keep,cancel,undo";

/// A label is short. What is longer is a text that happens to begin with such a word.
const LONGEST: usize = 14;

fn words(text: &str) -> Vec<String> {
    let text = text.to_lowercase().replace('&', " and ");
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}

fn is_among(list: &str, word: &str) -> bool {
    list.split(',').any(|w| w == word)
}

/// The risk whose list has a phrase that fits.
fn among(lists: &[(Risk, &str)], fits: impl Fn(&str) -> bool) -> Option<Risk> {
    lists.iter().find(|(_, phrases)| phrases.split(',').any(&fits)).map(|(risk, _)| *risk)
}

/// What pressing a button of this name does, as far as the name tells.
pub fn of(name: &str) -> Option<Risk> {
    let words = words(name);
    if words.len() > LONGEST || words.iter().any(|w| is_among(NEVER, w)) {
        return None;
    }
    let begins = |from: usize, phrase: &str| {
        let bare = phrase.trim_end_matches('$');
        let wanted: Vec<&str> = bare.split(' ').collect();
        words[from..].starts_with(&wanted.iter().map(|w| w.to_string()).collect::<Vec<_>>()) && (bare == phrase || words.len() == from + wanted.len())
    };
    let before = words.iter().take_while(|w| is_among(BEFORE, w)).count();
    (0..=before.min(words.len()))
        .find_map(|from| among(FIRST, |phrase| begins(from, phrase)))
        .or_else(|| among(LAST, |phrase| words.join(" ") == phrase || words.join(" ").ends_with(&format!(" {phrase}"))))
        .or_else(|| among(INSIDE, |part| name.contains(part)))
}

/// The risk that a question speaks of, like "Do you want to delete these 3 photos?".
pub fn in_question(text: &str) -> Option<Risk> {
    let words = words(text);
    let text = format!(" {} ", words.join(" "));
    let speaks_of = |phrase: &str| !phrase.ends_with('$') && text.contains(&format!(" {phrase} "));
    among(FIRST, speaks_of).or_else(|| among(LAST, speaks_of)).or_else(|| among(INSIDE, |part| text.contains(part)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_spend_or_delete() {
        for name in ["Buy now", "Pay $20.00", "Place your order", "Confirm and pay", "Agree & Pay", "Order", "Jetzt kaufen", "Payer 20 €", "Passer la commande", "تأكيد الطلب", "今すぐ購入"] {
            assert_eq!(of(name), Some(Spends), "{name}");
        }
        for name in ["Delete", "Delete photo.jpg", "🗑 Delete", "Yes, delete it", "Permanently delete", "Konto löschen", "Supprimer", "حذف", "削除する", "Empty Trash"] {
            assert_eq!(of(name), Some(Deletes), "{name}");
        }
    }

    #[test]
    fn names_that_do_not() {
        let long = "Delete these five apps right now, say the experts who looked at them all last year";
        for name in ["Save", "Add to cart", "PayPal", "Continue to payment", "Don't delete", "Undo delete", "Cancel order", "Order by date", "Nicht löschen", "How to pay", "Send", "Remove filter", "", long] {
            assert_eq!(of(name), None, "{name}");
        }
    }

    #[test]
    fn questions_speak_of_it_anywhere() {
        assert_eq!(in_question("Are you sure you want to delete 3 files?"), Some(Deletes));
        assert_eq!(in_question("Leave this page?"), None);
        assert_eq!(in_question("In what order?"), None);
    }
}
