# Amperfy 2.1.1 + Navidrome 0.66.0

Инструкция для iPhone. Названия пунктов Amperfy приведены на английском, как в исходниках этой версии.

## Офлайн и оригинальный звук

- **Settings → Library → Cache Size Limit** задаёт общий предел аудиокэша приложения. Значение `0` отображается как **No Limit** и снимает программный предел. При превышении заданного предела новые загрузки блокируются, существующие файлы сохраняются. **Complete Cache Size** показывает объём аудиокэша текущей учётной записи. [Настройки библиотеки][library] · [Очередь загрузок][queue]
- Для загрузки в меню трека, альбома или плейлиста выберите **Download**. После завершения включите **Settings → Offline Mode** для проверки воспроизведения без сети. Amperfy запускает до четырёх параллельных аудиозагрузок на очередь. Пользовательской настройки этого числа нет. Чтобы уменьшить фоновую активность, отключите **Auto-cache played tracks and download upcoming ones** в **Settings → Player, Stream & Scrobble**. Эта опция кэширует воспроизводимое аудио и заранее загружает до трёх следующих элементов. [Меню элемента][preview] · [Параллельность][parallel] · [Настройки плеера][player]
- В **Settings → Player, Stream & Scrobble** выберите **Raw/Original** в **Cache Format (Transcoding)** для новых загрузок. Amperfy вызывает Subsonic `download` без указания формата. Navidrome по умолчанию отдаёт оригинал. Исключения возникают, если включён `AutoTranscodeDownload` и для клиента задано транскодирование, либо если `EnableDownloads` отключён и сервер отклоняет запрос. Настройка формата применяется только к новым загрузкам. [Запросы Amperfy][api] · [Обработчик Navidrome][stream] · [Значения по умолчанию][serverconfig]
- Для потокового оригинала выставьте **Raw/Original** в **WiFi Streaming Format (Transcoding)** и **Cellular Streaming Format (Transcoding)**, а в соответствующих **Streaming Bitrate Limit** выберите **No Limit (default)**. В Navidrome запрос `stream` с `format=raw` обходит транскодирование. Если устройство не воспроизводит оригинальный формат, для этой сети можно выбрать **mp3 (default)** при доступном серверном транскодировании. [Настройки плеера][player] · [Обработка raw][raw]

## Быстрый доступ и команды

- Откройте **Library → Edit**, включите **Favorite Albums** и **Playlists**, перетащите их в начало списка за ручки и нажмите **Done**. Альбом добавляется в избранное через **Favorite** в его меню. Для самого экрана **Home** доступен блок **Recently Played Playlists**. Откройте **Home → Edit**, переместите его из **Hidden** в начало **Visible** в **Home Preferences**. Секции **Favorite Albums** на **Home** в этой версии нет. [Редактор Library][navigator] · [Названия разделов][labels] · [Редактор Home][homeeditor] · [Секции Home][sections]
- Для запуска конкретного альбома или плейлиста через iOS **Команды** (Shortcuts) включите **Settings → Display & Interaction → Detailed Information**. В меню объекта выберите **Copy ID to Clipboard**. Добавьте действие Amperfy **Play ID**, вставьте **ID** и выберите **Album** или **Playlist** в **Library Element Type**. Пустое поле **Account** использует активную учётную запись. Действие ищет объект по ID в локальной медиатеке Amperfy. [Меню элемента][preview] · [Действие Play ID][intent] · [Поиск объекта][intentmanager]

### Две кнопки на экране iPhone

Если команда уже видна в «Командах» на iPhone, откройте её меню, выберите «Поделиться» или «Сведения» и [добавьте на экран «Домой»](https://support.apple.com/guide/shortcuts/add-a-shortcut-to-the-home-screen-apd735880972/ios). Если её нет, откройте подписанный файл на iPhone или соберите команду **Play ID** по инструкции выше.

При уникальных названиях альбомов можно обойтись двумя действиями «URL» и «Открыть URL». Укажите один из адресов и оставьте активным нужный аккаунт Amperfy.

```text
amperfy://x-callback-url/searchAndPlay?searchTerm=YTM&searchCategory=album&shuffleOption=0&repeatOption=0
amperfy://x-callback-url/searchAndPlay?searchTerm=VK&searchCategory=album&shuffleOption=0&repeatOption=0
```

Команда запускает результат поиска в библиотеке Amperfy. При совпадающих именах выбирайте **Play ID**. [Обработка команд][intentmanager]

### Веб-плеер Navidrome

Откройте **Albums → Favourites** и сохраните адрес с окончанием `/app/#/album/starred` в закладках. В **Settings → Personal → Default View** можно выбрать избранные альбомы стартовым разделом. Явная настройка хранится в браузере. В [дополнительной сборке](../tools/navidrome/README.md) этот раздел открывается по умолчанию для слушателей. Для больших однодисковых альбомов используйте поиск над таблицей. В штатной сборке для быстрого просмотра больших подборок можно открыть одноимённый плейлист с постраничным выводом. [Настройка стартовой страницы][webhome]

### Дополнительная сборка Amperfy

В [патче для 2.1.1](../tools/amperfy/README.md) избранные альбомы появляются первыми на стандартном экране **Home**. В изменённой раскладке включите **Favorite Albums** в редакторе и перенесите в начало. Блок показывает первые два избранных альбома по названию. Чтобы они оставались на месте, держите в избранном нужную пару. В офлайне у альбома должен быть хотя бы один локальный трек.

Эта сборка проверяет запись файлов и ссылки на них, объединяет повторы в очереди и читает обложки радиостанций. Для обложек выберите режим, в котором разрешены изображения с сервера. Патч не меняет установленное приложение из App Store. Установка клиента с другим идентификатором создаёт отдельное хранилище. Сохраните имеющийся клиент с его кэшем.

## Смена ID, зависания и радио

- Navidrome сохраняет прежний ID трека, если сканер распознал перенос файла. При фактической смене ID Amperfy создаёт отдельную запись, а имя кэшированного файла привязано к старому ID. Откройте актуальный элемент онлайн и при необходимости загрузите только его. Если сменился ID объекта команды, замените **ID** в **Play ID**. [Сопоставление переносов][moves] · [Разбор треков][songs] · [Имя файла кэша][cache]
- Если зависли загрузки, проверьте сеть, свободное место, **Cache Size Limit** и выключен ли **Offline Mode**. В **Library → Downloads** откройте меню и выберите **Retry failed downloads** для ошибок. Если зависла активная очередь, **Cancel all downloads** отменяет задачи. Затем добавьте только нужные элементы заново. При повторении посмотрите **Settings → Support → Event Log**. Для диагностики сохраняйте медиатеку и пользовательские данные. Не удаляйте приложение или учётную запись и не используйте **Delete downloaded songs and podcast episodes**. [Меню Downloads][downloads] · [Управление очередью][queue] · [Журнал][support]
- Для радио выключите **Offline Mode**, откройте **Library → Radios** и потяните список вниз для обновления. Если раздел скрыт, включите его через **Library → Edit**. Navidrome передаёт список станций, а Amperfy открывает поток станции напрямую. Если станция видна, но молчит, проверьте доступность её **Stream URL** с устройства и попробуйте другую станцию. Радио требует сети, параметры транскодирования музыки к нему не применяются. В версии 2.1.1 парсер списка радиостанций не читает обложку станции. Наличие изображения на сервере можно проверить в веб-интерфейсе. [Парсер радио][radioparser] · [Список станций][radios] · [Подключение к потоку][backend] · [API Navidrome][ndradio]

[webhome]: https://github.com/navidrome/navidrome/blob/v0.66.0/ui/src/personal/SelectDefaultView.jsx
[radioparser]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/AmperfyKit/Api/Subsonic/SsRadioParserDelegate.swift
[library]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/Amperfy/SwiftUI/Settings/LibrarySettingsView.swift
[queue]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/AmperfyKit/Download/DownloadManager.swift
[preview]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/Amperfy/Screens/ViewController/EntityPreviewVC.swift
[parallel]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/AmperfyKit/Download/PlayableDownloadDelegate.swift
[player]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/Amperfy/SwiftUI/Settings/Player/PlayerSettingsView.swift
[api]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/AmperfyKit/Api/Subsonic/SubsonicServerApi.swift
[stream]: https://github.com/navidrome/navidrome/blob/v0.66.0/server/subsonic/stream.go
[serverconfig]: https://github.com/navidrome/navidrome/blob/v0.66.0/conf/configuration.go
[raw]: https://github.com/navidrome/navidrome/blob/v0.66.0/core/stream/legacy_client.go
[navigator]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/Amperfy/Screens/ViewController/LibraryNavigatorConfigurator.swift
[labels]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/AmperfyKit/Storage/LibraryDisplaySettings.swift
[homeeditor]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/Amperfy/Screens/ViewController/HomeEditorVC.swift
[sections]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/AmperfyKit/Storage/HomeSection.swift
[intent]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/Amperfy/Intents/AppIntents/PlayIDIntent.swift
[intentmanager]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/Amperfy/Intents/IntentManager.swift
[moves]: https://github.com/navidrome/navidrome/blob/v0.66.0/scanner/phase_2_missing_tracks.go
[songs]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/AmperfyKit/Api/Subsonic/SsSongParserDelegate.swift
[cache]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/AmperfyKit/Storage/CacheFileManager.swift
[downloads]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/Amperfy/Screens/ViewController/DownloadsVC.swift
[support]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/Amperfy/SwiftUI/Settings/Support/SupportSettingsView.swift
[radios]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/Amperfy/Screens/ViewController/RadiosVC.swift
[backend]: https://github.com/BLeeEZ/amperfy/blob/v2.1.1/AmperfyKit/Player/BackendAudioPlayer.swift
[ndradio]: https://github.com/navidrome/navidrome/blob/v0.66.0/server/subsonic/radio.go
