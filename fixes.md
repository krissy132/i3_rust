# Auftrag: i3neu-WM stabil reparieren, Integrationstests ausführbar machen und Ergebnisse verifizieren

Arbeite direkt im bestehenden Repository. Deine Aufgabe ist, den Window Manager (WM) zuverlässig zum Laufen zu bringen, die vorhandenen Tests vollständig zu reparieren und die Ergebnisse reproduzierbar nachzuweisen.

**Wichtig: Behaupte niemals, dass etwas funktioniert oder getestet wurde, wenn du es nicht tatsächlich ausgeführt und überprüft hast.** Keine vorschnellen Commits, keine übersprungenen Fehler und keine Scheinlösungen.

## 1. Zuerst den Repository-Zustand prüfen

Bevor du Änderungen vornimmst:

- Prüfe `git status`, den aktuellen Branch und den letzten Commit.
- Untersuche alle uncommitteten Änderungen.
- Prüfe, ob `x11-flush-fix.patch` vorhanden ist.
- Lies den Patch vollständig und vergleiche ihn mit dem aktuellen Quellcode.
- Verändere oder überschreibe keine bestehenden Benutzeränderungen ungeprüft.

Der committete Stand war `992581a`.

## 2. Den X11-Flush-Fix einspielen

Der bisherige Fehler liegt darin, dass Requests von x11rb nur in dessen Ausgabepuffer landen und nicht zuverlässig beim X-Server ankommen.

Der Patch `x11-flush-fix.patch` enthält zwei wesentliche Änderungen:

1. In `subscribe()` muss der Request mit `.check()?` tatsächlich an den X-Server gesendet und das Ergebnis geprüft werden.
2. Am Ende von `handle_event_safely` muss ein `flush()` sicherstellen, dass auch Layout- und Fensterverwaltungsbefehle übertragen werden.

Spiele den Patch ein, sofern er zum aktuellen Code passt.

Prüfe dabei besonders:
- Werden die Event-Masken tatsächlich beim X-Server registriert?
- Werden Layout-Requests tatsächlich übertragen?
- Werden Fehler beim Senden von Requests korrekt behandelt?
- Funktionieren alle relevanten Event-Pfade?
- Werden Fenster tatsächlich gemappt und korrekt positioniert?

**Wichtig:** Ein früherer Versuch nur mit `.check()` führte zu 1x1-Pixel-Fenstern, die nicht korrekt gemappt wurden. Deshalb müssen beide Teile des Fixes zusammen geprüft werden.

## 3. Alle Integrationstests kompilierbar machen

Qwen hat bereits ein Test-Harness mit Xvfb und folgenden Dateien angelegt:

- `common/mod.rs`
- `x11_integration.rs`
- `ipc_e2e.rs`
- `robustness.rs`

Zusammen umfassen die neuen Tests ungefähr 1.200 Zeilen.

Diese Tests sind bisher nicht erfolgreich kompiliert worden.

Führe zunächst aus:

```bash
cargo test --workspace --no-run
```

Behebe sämtliche Compilerfehler. Bereits bekannte Fehler:

- Falscher Name der Umgebungsvariable: `CARGO_BIN_EXE_i3neu_wm` statt `CARGO_BIN_EXE_i3neu-wm`.
- Fehlende Trait-Imports, unter anderem `ConnectionExt` und `BufRead`.
- Falsche x11rb-0.14-Typen:
  - `override_redirect` erwartet den passenden `u32`-Wert.
  - `WindowClass::INPUT_OUTPUT` muss dem tatsächlich verwendeten x11rb-Typ entsprechen.
- `Rect::new` ist nicht `const`, darf also nicht innerhalb einer `const`-Definition aufgerufen werden.

Das ist nur die bisher bekannte Fehlerliste. Suche selbstständig nach weiteren Compilerfehlern.

**Arbeitsregel:** Prüfe die tatsächlichen API-Definitionen von x11rb 0.14, bevor du Typen oder Imports änderst. Keine willkürlichen Casts und keine Umgehung der Typprüfung.

Erst wenn `cargo test --workspace --no-run` vollständig erfolgreich ist, mit der Ausführung der Tests fortfahren.

## 4. Sicherstellen, dass die Tests den echten WM testen

Die Integrationstests müssen den tatsächlichen Window Manager starten und dürfen nicht nur dessen Komponenten simulieren.

Verwende Xvfb als echten virtuellen X-Server.

Mindestens folgende Eigenschaften müssen nachgewiesen werden:

### X11-Integration

- Der echte WM-Prozess startet erfolgreich.
- Die X11-Verbindungen werden korrekt hergestellt.
- Die Substructure-Redirect-Maske ist aktiv.
- Drei gestartete xterms werden tatsächlich vom WM verwaltet.
- Die Fenster werden gemappt.
- Die Fenster erhalten unterschiedliche, sinnvolle Geometrien.
- Die Fenster liegen nicht mehr alle übereinander.
- Die Geometrien werden direkt über X11 überprüft.

Erwartetes Ergebnis bei drei Fenstern auf einem 1280x720-Desktop:

| Fenster | Erwartete Geometrie |
|---|---|
| Links | 640x720 |
| Rechts oben | 640x360 |
| Rechts unten | 640x360 |

Die exakten Positionen müssen zum implementierten Layout passen.

### IPC-End-to-End

Der `status`-Befehl muss die tatsächlich verwalteten Fenster zurückgeben.

Bei drei gestarteten Fenstern muss `status` drei Fenster melden.

Nicht ausreichend:
- Nur prüfen, ob der IPC-Prozess erreichbar ist.
- Nur Mock-Daten verwenden.
- Nur interne Datenstrukturen testen.
- Einen erfolgreichen Status melden, ohne die Fenster tatsächlich über X11 zu überprüfen.

### Robustheit

Teste insbesondere:
- WM-Neustart.
- Doppelte WM-Starts.
- Ungültige IPC-Anfragen.
- Unerwartet beendete Client-Prozesse.
- Nicht erreichbare oder veraltete Sockets.
- Fehlerhafte X11-Events.
- Panics während der Event-Verarbeitung, soweit der Testmechanismus dies vorsieht.

## 5. Socket-Test reparieren

Der Test `bind_cleans_stale_socket` schlägt beim zweiten Testlauf weiterhin fehl.

Das muss zuverlässig behoben werden.

Untersuche die Ursache, statt den Test einfach zu deaktivieren oder seine Assertions abzuschwächen.

Verwende `tempfile` für isolierte Testverzeichnisse und Socket-Pfade.

Anforderungen:

- Jeder Testlauf verwendet einen eigenen temporären Socket-Pfad.
- Temporäre Ressourcen werden zuverlässig aufgeräumt.
- Alte Sockets werden korrekt erkannt und behandelt.
- Der Test funktioniert auch bei zwei unmittelbar aufeinanderfolgenden vollständigen Testläufen.
- Tests dürfen sich nicht gegenseitig beeinflussen.
- Keine fest codierten globalen Socket-Pfade verwenden, sofern das vermeidbar ist.

## 6. Testhook aus dem Produktivcode entfernen oder absichern

Der Testhook `panic_hook_after_event` liest aktuell bei jedem Event eine Umgebungsvariable.

Das gehört nicht in den normalen Produktivbetrieb.

Prüfe eine saubere Lösung:

- Entweder vollständige Trennung von Test- und Produktivcode.
- Oder ein explizites Cargo-Feature, das ausschließlich für Tests aktiviert wird.

Berücksichtige dabei, dass Integrationstests die Bibliothek beziehungsweise das Binary unter Umständen ohne `#[cfg(test)]` kompilieren.

Die Release-Binary darf keine unnötigen Test-Hooks oder laufenden Umgebungsvariablen-Abfragen für diesen Zweck enthalten.

Überprüfe das zusätzlich mit:

```bash
cargo build --workspace --release
```

## 7. Wiederholbarkeit beweisen

Ein einzelner erfolgreicher Testlauf reicht ausdrücklich nicht aus.

Führe nach Abschluss aller Änderungen diese Befehle in dieser Reihenfolge aus:

```bash
cargo fmt --all -- --check
cargo test --workspace --no-run
cargo test --workspace
cargo test --workspace
cargo build --workspace --release
```

Beide vollständigen Testläufe müssen erfolgreich sein.

Prüfe insbesondere:
- Keine sporadischen Socket-Fehler.
- Keine Race Conditions.
- Keine Abhängigkeit von der Reihenfolge der Tests.
- Keine hängen gebliebenen WM-Prozesse.
- Keine hängen gebliebenen Xvfb-Prozesse.
- Keine Testdaten, die von vorherigen Läufen übernommen werden.

Wenn ein Test fehlschlägt, untersuche die Ursache und wiederhole anschließend die vollständige Testsequenz.

## 8. Fehlende Projektinfrastruktur ergänzen

Diese Bestandteile fehlen bisher und müssen geprüft beziehungsweise angelegt werden:

### `scripts/check.sh`

Erstelle ein reproduzierbares Prüfs script, das mindestens Formatierung, Kompilierung und die vollständigen Workspace-Tests prüft.

### CI

Ergänze eine CI-Konfiguration, die:
- Die notwendigen Rust-Abhängigkeiten installiert.
- Xvfb und sonstige erforderliche Testprogramme bereitstellt.
- Die Formatierungsprüfung ausführt.
- Den Workspace kompiliert.
- Die vollständigen Tests ausführt.
- Bei Fehlern zuverlässig fehlschlägt.

### `.gitattributes`

Sorge für einheitliche LF-Zeilenenden.

Die Cargo.toml-Dateien zeigen aktuell 20 bis 30 geänderte Zeilen, die offenbar nur durch CRLF-Unterschiede entstanden sind.

Reduziere solche unnötigen Diffs und prüfe anschließend die tatsächlichen inhaltlichen Änderungen.

## 9. Single-Instance und bestehende Funktionalität erhalten

Folgende bereits funktionierende Eigenschaften dürfen nicht kaputtgehen:

- Ein zweiter WM-Start meldet sauber: `another i3neu window manager is already running`.
- Die Single-Instance-Sperre funktioniert.
- Der Fix für 0-Pixel-Fenster bei tiefen Splits bleibt erhalten.
- Der Fehler `ScreenFull` bleibt korrekt behandelt.
- `status` liefert echte Fenster statt einer leeren Liste.

Teste diese Funktionen erneut nach den Änderungen.

## 10. Commit-Regeln

Erstelle keinen Commit, bevor sämtliche folgenden Bedingungen erfüllt sind:

- `cargo test --workspace --no-run` erfolgreich.
- Zwei vollständige aufeinanderfolgende `cargo test --workspace`-Läufe erfolgreich.
- Release-Build erfolgreich.
- Xvfb-Integrationstests tatsächlich ausgeführt.
- Drei-Fenster-Layout nachweislich korrekt.
- IPC liefert die tatsächlichen Fenster.
- Socket-Test besteht bei beiden Läufen.
- Keine unbeabsichtigten Änderungen an bestehenden Funktionen.

Prüfe vor dem Commit außerdem:

```bash
git diff --check
git status
git diff --stat
```

Commit-Nachrichten dürfen nur Ergebnisse behaupten, die tatsächlich überprüft wurden.

## 11. Abschlussbericht

Gib nach Abschluss einen sachlichen Bericht mit folgenden Informationen aus:

1. Welche Dateien wurden geändert?
2. Welche Fehler wurden gefunden?
3. Welche Fehler wurden behoben?
4. Wie wurde der Flush-Fehler verifiziert?
5. Welche Tests wurden tatsächlich ausgeführt?
6. Wie viele Tests bestanden beziehungsweise schlugen fehl?
7. Waren beide vollständigen Testläufe erfolgreich?
8. Welche X11-Geometrien hatten die drei Fenster?
9. Was meldete der echte IPC-Status?
10. Wurde ein Release-Build erfolgreich erstellt?
11. Wurde ein Commit erstellt? Wenn ja, mit welcher Commit-ID?

Unterscheide klar zwischen:
- erfolgreich kompiliert,
- erfolgreich ausgeführt,
- tatsächlich auf Xvfb getestet,
- noch nicht getestet,
- fehlgeschlagen.

**Letzte und wichtigste Regel: Keine Tests deaktivieren, keine Assertions abschwächen, keine Fehler verschweigen und keine Erfolge erfinden. Wenn etwas nicht funktioniert, dokumentiere den tatsächlichen Fehler und arbeite daran weiter.**