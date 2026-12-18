# Politique de confidentialité de QDW Client

*Version du 18 décembre 2026. [English version](PRIVACY.md).*

QDW Client affiche sur votre ordinateur un bureau qui fonctionne sur un serveur. Ameleo édite le
client, mais n'exploite pas les serveurs auxquels vous vous connectez : c'est votre organisation,
ou vous-même, qui les choisissez et les exploitez.

## En bref

- Ameleo ne reçoit aucune donnée du client. Il n'y a ni télémétrie, ni publicité, ni rapport de
  plantage, ni compte chez Ameleo.
- Le client n'échange des données qu'avec les serveurs auxquels vous vous connectez et avec les
  appareils que vous choisissez d'utiliser.
- Caméras, micro, son, presse-papiers, imprimantes, scanners et appareils USB sont tous désactivés
  tant que vous ne les activez pas dans les paramètres.

## Ce que le client envoie au serveur auquel vous vous connectez

| Donnée | Quand |
|---|---|
| Nom d'utilisateur et mot de passe, ou connexion au broker dans votre navigateur | à la connexion |
| Frappes au clavier et mouvements de la souris, taille et échelle de la fenêtre ou des écrans, formats vidéo que votre ordinateur décode | pendant la session |
| Adresses réseau de votre ordinateur, nécessaires pour établir la liaison | à la connexion |
| Noms et formats de vos caméras | si vous avez activé les caméras |
| Images de la caméra | si vous avez activé les caméras, pendant qu'une application du bureau distant s'en sert |
| Son du micro | si vous avez activé le micro, pendant que le bureau distant enregistre |
| Textes, images et fichiers que vous copiez | si vous avez activé le presse-papiers |
| Noms de vos imprimantes et scanners, documents imprimés ou numérisés | si vous avez activé les imprimantes, pour les appareils que vous choisissez |
| Échanges avec un appareil USB | si vous avez activé les appareils USB, pour ceux que vous choisissez |

La session est chiffrée : la vidéo, le son et les appareils toujours (DTLS et SRTP), la connexion
par HTTPS. Si vous ouvrez une adresse non chiffrée (`http://` ou `ws://`), le client n'envoie pas
votre mot de passe, sauf vers votre propre ordinateur.

Le serveur peut désigner des serveurs d'aide à la connexion : un serveur STUN voit votre adresse
réseau, et un relais (TURN), qui peut transporter la session, voit les adresses et le volume de
données, pas le contenu.

L'organisation qui exploite le serveur est responsable de l'usage qu'elle fait de ces données.
Demandez-lui sa propre politique.

## Ce qui reste sur votre ordinateur

- Dans le registre de Windows, pour votre compte : les paramètres, la place des fenêtres, les
  serveurs et brokers que vous avez approuvés, les certificats que vous avez acceptés, et les
  imprimantes et modèles USB que vous avez choisi d'utiliser toujours.
- Dans le Gestionnaire d'identification de Windows, qui les protège : le mot de passe, si vous
  cochez la case pour le mémoriser, et le jeton qui vous garde connecté au broker.

Le client n'écrit aucun fichier journal. Lancé depuis un terminal, il y affiche son journal.

Quand les imprimantes sont activées, le client cherche les imprimantes et les scanners de votre
réseau local et leur demande leur nom et leurs fonctions.

## Supprimer ces données

- Désinstaller la version du Microsoft Store supprime ce qu'elle a gardé dans le registre.
- Les mots de passe et les jetons restent dans le Gestionnaire d'identification de Windows :
  supprimez-y les entrées dont le nom commence par `qdwc/` ou `qdwc-broker/`.

## Microsoft

Si vous installez le client depuis le Microsoft Store, Microsoft traite des données selon
[sa propre déclaration](https://privacy.microsoft.com/privacystatement) et peut fournir à Ameleo
des statistiques globales, comme le nombre d'installations.

## Contact

Ameleo, opensource@ameleo.fr. Ameleo ne détient aucune donnée du client à votre sujet et n'a donc
rien à communiquer, corriger ou supprimer. Vous pouvez aussi vous adresser à la
[CNIL](https://www.cnil.fr/).

Les changements de cette politique sont datés ci-dessus, et leur historique est public avec le
code source.
