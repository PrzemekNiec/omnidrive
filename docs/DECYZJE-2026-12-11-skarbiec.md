# Skarbiec — decyzje z 2026-12-11

Zastępuje dotychczasowy plan naprawy przeglądu i roadmapę (`docs/superpowers/plans/`, STATUS).
Rejestr znalezisk w `ARCHITECTURE.md` zostaje jako źródło wiedzy o `angeld`, nie jako lista zadań.

## Cel

Proste, lekkie narzędzie — **szafa pancerna na najważniejsze dokumenty**, nie kopia Google Drive.
Dla Przemka i Kasi, jeden wspólny Skarbiec, kilka komputerów. Docelowo do 10 GB, na start kilkaset MB.

## Jak działa

**Sesja na własnym komputerze:** uruchamiam `Skarbiec.exe` → hasło → program pobiera z chmury
spis plików → dociąga zmienione zaszyfrowane kawałki do lokalnej zaszyfrowanej kopii → odszyfrowuje
do ukrytego folderu roboczego i podpina go jako **O:** → pracuję → „Zamknij Skarbiec": zmiany
szyfrowane, dzielone 2+1, wysyłane do **3 z 3** dostawców, nowy spis w chmurze, folder roboczy
skasowany, O: odpięte, program się kończy. Wysyłka rusza już w trakcie sesji po zapisaniu pliku.
Gdy dostawca nie odpowiada — uczciwy status „2 z 3", brakująca część czeka zaszyfrowana do
następnego uruchomienia.

**Dwie osoby naraz:** znacznik „otwarty na: Lenovo od 14:02" w chmurze; druga osoba dostaje
podgląd tylko do odczytu.

**Pendrive awaryjny (obcy komputer, rzadko):** program + zaszyfrowana konfiguracja, zero
dokumentów, kilka identycznych egzemplarzy. Hasło + jednorazowy kod z kartki → lista plików →
pobierz wybrany → koniec. Tylko odczyt, klucze chmurowe tylko do odczytu, nic nie zapisuje
na komputerze. Po użyciu program w domu proponuje zmianę hasła i kluczy.

**Ochrona przed degradacją:** przy każdym otwarciu szybkie sprawdzenie (obecność, rozmiar,
suma kontrolna u każdego dostawcy, bez pobierania); raz w miesiącu głębokie (losowa próbka
pobrana i odszyfrowana); brakująca lub uszkodzona część odtwarzana z dwóch pozostałych.

## Zasady, których nie łamiemy

1. Nic nie działa w tle ani nie startuje z Windows. Klucze w pamięci tylko podczas sesji.
2. Każdy kawałek u 3 dostawców (2 części danych + 1 parzystości; dowolne 2 odtwarzają całość).
3. Wyłącznie kryptografia symetryczna (Argon2id → klucz Skarbca → AES-256) — odporna na
   komputery kwantowe z założenia. Żadnej asymetrii w drodze do chmury.
4. Jedno hasło na Skarbiec. Poświadczenia do chmury szyfrowane tym hasłem (nie DPAPI) — przenośne.
5. Odszyfrowane pliki istnieją tylko w trakcie sesji i tylko w folderze roboczym
   (zalecany BitLocker na dyskach komputerów).
6. Statusy mówią prawdę: „zabezpieczone" znaczy 3/3 potwierdzone przez dostawców.
7. Kartka ratunkowa: hasło, klucz odzyskiwania, jednorazowe kody awaryjne, dostęp do 3 dostawców.

## Poza zakresem (nie budujemy; z `angeld` nie przenosimy)

Daemon i workery w tle, tray, autostart, instalator · Cloud Files API (placeholdery, sync root) ·
rozszerzenie powłoki i Named Pipe · sieć LAN między komputerami · udostępnianie linkiem ·
wielu użytkowników, role, sesje, zaproszenia, logowanie Google · Windows Hello · klucze urządzeń,
akceptowanie urządzeń, hybryda X25519/ML-KEM dla urządzeń · panel WWW · aplikacja mobilna.

## Architektura

Nowy program (`skarbiec`), nie przeróbka `angeld`. Reużywa sprawdzonych modułów jako biblioteki:
`omnidrive-core` (kryptografia, podział 2+1), pakowanie, wysyłka i pobieranie S3, kopia metadanych,
klucze odzyskiwania, logika sprawdzania i naprawy. `angeld` zamrożony — po przejściu usuwany.
Interfejs: jedno małe okno natywne (rekomendacja: `eframe`), jeden plik `.exe`, bez serwera HTTP.

## Kolejność prac (bloki po ~2 h, każdy kończy się testem)

| # | Blok | Gotowe, gdy |
|---|------|-------------|
| 0 | Cenniki B2/R2/Scaleway + inwentaryzacja modułów do przeniesienia + czy w chmurze są dane do zachowania | Lista modułów; potwierdzone darmowe progi przy 10 GB |
| 1 | Szkielet `skarbiec`: nowy Skarbiec, hasło, zaszyfrowana konfiguracja 3 dostawców | Test: konfiguracja otwiera się tylko właściwym hasłem |
| 2 | Wysyłka: szyfrowanie + 2+1 + 3/3 + spis plików w chmurze | Test na kubełkach testowych: plik u 3 dostawców |
| 3 | Otwieranie: spis z chmury, lokalna zaszyfrowana kopia, folder roboczy, `subst O:` | Plik z bloku 2 odczytany bajt w bajt na drugim komputerze |
| 4 | Zamykanie: wykrywanie zmian, wysyłka w trakcie sesji, kasowanie folderu, znacznik „otwarty na" | Zmiana na Lenovo widoczna na komputerze Kasi |
| 5 | Sprawdzanie szybkie i głębokie + naprawa z 2 części | Test: skasowana część u jednego dostawcy wraca |
| 6 | Kosz 30 dni — ochrona przed przypadkowym skasowaniem | Skasowany plik do odzyskania przez 30 dni, potem usunięty u 3 dostawców |
| 7 | Pendrive awaryjny: tylko odczyt, kody jednorazowe, klucze tylko do odczytu | Pobranie pliku na czystym komputerze bez śladu w rejestrze i `%LOCALAPPDATA%` |
| 8 | Kartka ratunkowa + zmiana hasła i kluczy | Odtworzenie Skarbca na czystym komputerze wyłącznie z kartki |
| 9 | Test na żywo Lenovo + komputer Kasi; usunięcie `angeld` z repo | Scenariusze z „Jak działa" przechodzą na prawdziwych maszynach |

## Rozstrzygnięte

- Kosz: skasowane pliki trzymane **30 dni**.
- Wersje plików: **nie trzymamy** poprzednich wersji.

## Bezpieczeństwo Lenovo — ponad wszystkim innym

Lenovo to główny komputer produkcyjny. Żadnych utraconych ani zaszyfrowanych danych.
- Testy i rozwój wyłącznie na katalogach tymczasowych i osobnych kubełkach testowych —
  nigdy `%LOCALAPPDATA%\OmniDrive`, `OmniSync`, prawdziwe kubełki ani litera `O:`.
- Program kasuje tylko to, co sam utworzył: folder roboczy oznaczony własnym znacznikiem,
  sprawdzanym przed każdym kasowaniem; nigdy ścieżki podanej z zewnątrz.
- Każda operacja na pliku poprzedzona logiem z pełną ścieżką; przy wątpliwości — stop i pytanie.
