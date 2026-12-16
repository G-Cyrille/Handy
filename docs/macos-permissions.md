# Conserver les permissions macOS entre deux builds

Cette procédure concerne les builds locaux du fork, en particulier l'app
quotidienne `/Applications/Handy Screenshot Test.app`. Elle s'applique après
un développement comme après une intégration upstream. Une demande de
vérification documentaire n'autorise pas à remplacer ou relancer cette app,
modifier ses réglages système ou réinitialiser ses permissions.

## Ce qui doit rester stable

Les autorisations macOS, gérées par TCC, ne suivent pas simplement le nom affiché
de l'app. Deux bundles nommés pareil ne partagent pas nécessairement leurs droits.
Changer le nom n'est pas une procédure de réparation.

Pour réutiliser les autorisations existantes, conserver :

- Le bundle identifier signé : `com.pais.handy.screenshot-test`.
- L'identité Apple Development existante, configurée dans le fichier ignoré
  `src-tauri/tauri.screenshot-test.conf.json`. Ne pas la remplacer par `"-"`,
  une signature ad hoc, ni générer une nouvelle identité à chaque build.
- La designated requirement et les entitlements du bundle précédent. Les
  entitlements Microphone et audio-input sont définis dans
  `src-tauri/Entitlements.plist`. Conserver aussi la description d'usage du micro
  dans `Info.plist`.
- Le chemin d'installation `/Applications/Handy Screenshot Test.app`, puis
  un lancement normal du bundle via Finder ou LaunchServices.

Une signature ad hoc repose sur le code du build : sa designated requirement
peut changer à chaque compilation. Un identifiant identique ne compense pas ce
changement. Inversement, `codesign --verify` valide une signature, pas l'état
des autorisations Microphone, Accessibility ou Screen Recording. Il faut aussi
vérifier ces autorisations dans l'app et macOS après installation.

## Construire et vérifier avant de remplacer l'app

1. Partir de la version combinée validée, normalement `personal/main`. Le dossier
   `target/meetings-worktree` et les anciens worktrees ne sont pas la source
   canonique d'une nouvelle installation.
2. Vérifier la présence de `src-tauri/tauri.screenshot-test.conf.json` dans le
   worktree utilisé. S'il manque, copier la configuration locale existante en
   préservant son identifier et son identité de signature. Si le certificat
   correspondant n'est pas disponible, arrêter l'installation et le signaler.
   Un build ad hoc n'est pas un fallback acceptable pour l'app quotidienne.
3. Construire le bundle avec cette configuration :

   ```sh
   bun run tauri build --debug \
     --config src-tauri/tauri.screenshot-test.conf.json \
     --bundles app
   ```

4. Vérifier le bundle construit et comparer son identité à celle de l'app
   installée, avant tout remplacement :

   ```sh
   APP='/Applications/Handy Screenshot Test.app'
   NEW='src-tauri/target/debug/bundle/macos/Handy Screenshot Test.app'

   codesign --verify --deep --strict --verbose=2 "$NEW"
   codesign -dr - "$APP"
   codesign -dr - "$NEW"
   codesign -d --entitlements - "$APP"
   codesign -d --entitlements - "$NEW"
   plutil -extract CFBundleIdentifier raw -o - "$APP/Contents/Info.plist"
   plutil -extract CFBundleIdentifier raw -o - "$NEW/Contents/Info.plist"
   ```

   Comparer la ligne `designated =>`, pas les lignes `Executable=`, dont les
   chemins sont différents. Le bundle identifier, la designated requirement et
   les entitlements doivent correspondre. Si ce n'est pas le cas, corriger le
   build avant de toucher à l'installation. Ne pas re-signer le bundle après
   cette vérification ou après sa copie.

## Installer et lancer, seulement sur demande

1. Vérifier qu'aucune dictée ou réunion n'est en cours. Demander à Cyrille de
   suspendre les déclenchements externes, notamment OpenLogi, pendant le
   remplacement et le premier lancement. Ne pas arrêter ces autres applications
   ou leurs agents sans autorisation.
2. Quitter proprement uniquement Handy Screenshot Test et attendre sa fermeture
   complète, y compris son worker de transcription.
3. Sauvegarder le bundle précédent et le profil complet
   `~/Library/Application Support/com.pais.handy.screenshot-test`. Copier le
   profil app fermée pour conserver un ensemble SQLite cohérent, fichiers WAL
   compris s'ils sont présents.
4. Remplacer le bundle complet au même chemin, sans changer sa signature, puis
   vérifier la copie avec `codesign --verify --deep --strict` et comparer à
   nouveau sa designated requirement à celle de la sauvegarde. Ne pas remplacer
   ce build combiné par la release officielle `/Applications/Handy.app`.
5. Ouvrir le bundle exact depuis Finder, ou via LaunchServices :

   ```sh
   open '/Applications/Handy Screenshot Test.app'
   ```

   Attendre l'initialisation et vérifier l'état des permissions dans Handy.
   Utiliser le chemin complet : plusieurs bundles de build ou de sauvegarde
   peuvent porter le même nom ou le même identifier sur cette machine.

6. Vérifier le micro, l'Accessibility et, si les screenshots ou Réunions sont
   utilisés, les autorisations de capture d'écran et d'audio système concernées.
   Confirmer le fonctionnement réel avec Cyrille avant de déclarer les droits
   conservés. Réactiver ensuite les déclenchements externes.

## Commandes CLI et premier lancement

Les flags `--toggle-transcription`, `--toggle-post-process` et `--cancel` sont
destinés à une instance déjà ouverte. Le second processus transmet ses arguments
à cette instance puis se termine.

Ne pas utiliser le binaire interne pour démarrer la première instance depuis
un terminal, un script ou OpenLogi pendant l'installation : selon le contexte,
macOS peut attribuer la demande Microphone au lanceur. Un déclenchement externe
pendant que Handy est fermé peut donc démarrer une instance dans un autre
contexte que celle lancée depuis Finder.

Exemple de séquence, en deux étapes distinctes :

```sh
# D'abord lancer le bundle normalement et attendre qu'il soit prêt.
open '/Applications/Handy Screenshot Test.app'

# Seulement quand l'instance est prête : envoyer une commande.
'/Applications/Handy Screenshot Test.app/Contents/MacOS/handy' --toggle-post-process
```

Le 1 novembre 2026, la nouvelle app avait la même designated requirement et les
mêmes entitlements que l'ancienne, mais l'instance démarrée par OpenLogi avec
`--toggle-post-process` affichait le micro comme non autorisé. Après fermeture
et lancement macOS normal, les permissions et les réglages ont été retrouvés,
sans reset TCC. C'est l'observation de cet incident, pas une garantie universelle
que tout problème de micro vient du lanceur.

## Si une permission semble perdue

1. Contrôler le bundle et le processus réellement utilisés, pas seulement le nom
   visible dans Réglages Système. Refaire les comparaisons de signature avec la
   sauvegarde. Ne pas ouvrir accidentellement une ancienne copie ou un build
   différent.
2. Après suspension des déclenchements externes et fermeture propre, relancer
   le bundle installé normalement. Vérifier si un script ou un agent a redémarré
   l'app avant ce lancement. La ligne de commande et le processus parent sont
   des indices ; ils ne prouvent pas à eux seuls l'état des droits TCC.
3. Si l'autorisation Microphone a réellement été refusée, macOS peut ne plus
   afficher de nouvelle demande. Demander à Cyrille de vérifier l'entrée exacte
   dans Réglages Système > Confidentialité et sécurité > Microphone, puis
   l'Accessibility et la capture d'écran selon le besoin. Le bouton de demande
   de Handy ne peut pas rétablir seul une permission refusée par macOS.
4. Un reset TCC est un dernier recours qui exige une autorisation explicite
   distincte de Cyrille, limitée au service et au bundle concernés. Une mise à
   jour normale ne comprend aucun `tccutil reset`, suppression de base TCC,
   renommage de l'app ni re-signature ad hoc.

## Builds de développement isolés

`bun run tauri dev` et le binaire brut ne remplacent pas le bundle signé installé
pour vérifier la conservation de ses permissions.

Le profil de données `Handy Meetings Dev` est isolé par
`test_build::isolate_config`, mais son bundle réutilise volontairement l'identité
signée de Screenshot Test sur ce Mac. Cet isolement des données n'est pas un
isolement TCC. Conserver la signature prévue, suivre
[la procédure du build isolé](meetings-v1.md) et ne pas copier ce bundle de test
par-dessus l'app quotidienne.
