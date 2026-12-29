# LEX Native

Локальный помощник для Windows x64. Rust управляет запросами, историей, голосовым вводом, отменой и дочерними процессами. Интерфейс использует Slint и Win32. Это исходники для разработки. Установщик, личный профиль и предобученные модели в репозиторий не входят.

## Управление

- Enter отправляет сообщение, Shift+Enter переносит строку. Новые вопросы ждут окончания текущего ответа в порядке отправки. Отложенные вопросы обрабатываются в диалоге без запуска команд Windows. Кнопка остановки прерывает ответ и очищает очередь. Очередь хранится в памяти только до закрытия приложения.
- В настройках на странице «Интерфейс» выберите экран запуска, конкретный монитор или следование за активным окном и нажмите «Сохранить». Если заданный дисплей недоступен, капсула переходит на основной. Windows может переназначить номера дисплеев при изменении конфигурации.
- При голосовом ответе капсула показывает текст по мере начала звучания фрагментов. Для текстового вопроса остаётся потоковый вывод.

## Проверка и сборка

В PowerShell с Git, rustup и GNU binutils для Windows x64 (ld, dlltool) в PATH выполните команды из корня. Для первой загрузки зависимостей нужен доступ к реестру Cargo либо заполненный кэш.

~~~powershell
rustup toolchain install 1.85.1-x86_64-pc-windows-gnu --profile minimal --component rustfmt,clippy
cargo +1.85.1-x86_64-pc-windows-gnu fmt --all -- --check
cargo +1.85.1-x86_64-pc-windows-gnu clippy --locked --workspace --all-targets -- -D warnings
cargo +1.85.1-x86_64-pc-windows-gnu test --locked --workspace
cargo +1.85.1-x86_64-pc-windows-gnu build --locked --release -p lex-app
.\target\release\lex-native.exe --version
.\target\release\lex-native.exe local .\trial-profile 'Который час?'
~~~

Аппаратные тесты помечены ignored. Их запускают по отдельности с подготовленными локальными ресурсами. Для полной работы нужен совместимый комплект моделей и нативных программ. Python и Node.js для запуска приложения не требуются.

## Локальные ресурсы

Используйте папку с коротким ASCII-путём. Имена, относительные пути и контрольные суммы пакетов указаны в [описании моделей](crates/lex-app/assets/model-packs.json). Исполняемые файлы и DLL берите только из проверенных поставок, соблюдая условия их лицензий.

- models/llm и runtime/llama — Qwen3.5 4B Q4_K_M и llama.cpp для CPU. Для поддерживаемой NVIDIA возможен runtime/llama-cuda с совместимым драйвером. Служба llama-server использует локальный адрес loopback.
- models/vosk и runtime/vosk — русская акустическая модель и libvosk.dll. models/parakeet-native, runtime/parakeet, models/whisper-native и runtime/whisper — дополнительные движки распознавания.
- models/piper и runtime/piper — голос ru_RU-denis-medium, piper.exe, eSpeak NG и ONNX Runtime.
- Распознавание экрана использует дополнительные OCR и Vision ресурсы. Это отдельные компоненты со своими условиями распространения.

Рядом с lex-desktop.exe оставьте lex-native.exe для вспомогательных процессов. Для пробы создайте пустой профиль и отключите активацию по имени до проверки микрофона. Не перезаписывайте существующие настройки.

~~~powershell
$assets = 'D:\LexAssets'
$profileDir = New-Item -ItemType Directory -Path .\new-lex-profile
'{"wake_enabled":false}' | Set-Content "$profileDir\settings.json" -Encoding ascii
.\target\release\lex-desktop.exe --assets $assets --runtime "$assets\runtime" --profile $profileDir
~~~

Используйте значок LEX в области уведомлений для настроек и выхода. По умолчанию для ручного ввода удерживают правый Alt. Голосовые и текстовые команды могут действовать на текущем рабочем столе. Внешние службы, веб-поиск и интеграции настраиваются отдельно.

## Лицензии

Исходники LEX и три сигнала приложения в crates/lex-app/assets/sounds распространяются по [GPL-3.0-only](LICENSE). Зависимости и встроенные сторонние материалы сохраняют собственные лицензии. [Nunito](crates/lex-capsule/assets/fonts/Nunito-OFL.txt) используется по SIL OFL. [Neat Icons Free](crates/lex-app/assets/neat/LICENSE.txt) используются в интерфейсе приложения. Не перепродавайте и не распространяйте их как набор иконок.
