// HTTP-сервер на Go: приложение формата apps/<id>, ядро собирает этот файл
// через `go build -o %TEMP%` и запускает отдельным процессом. Только stdlib —
// одиночному входу go.mod не нужен, как у store/hello_go.
//
// Сервер слушает 127.0.0.1:8080 и пишет в консоль каждый входящий запрос —
// живое доказательство, что внутри Vanguard OS работает полноценный сетевой
// сервис на Go. Живёт, пока открыто консольное окно: stdin приложений
// оболочки закрыт (Stdio::null), поэтому пауза по Enter не работала бы —
// закрытие окна и есть «стоп».
package main

import (
	"fmt"
	"net/http"
	"time"
)

func logReq(r *http.Request) {
	fmt.Printf("%s  %s %s от %s\n", time.Now().Format("15:04:05"), r.Method, r.URL.Path, r.RemoteAddr)
}

func main() {
	http.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		logReq(r)
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		fmt.Fprint(w, "<h1>Vanguard OS</h1><p>Этот ответ отдал HTTP-сервер на Go.</p>")
	})
	http.HandleFunc("/ping", func(w http.ResponseWriter, r *http.Request) {
		logReq(r)
		w.Header().Set("Content-Type", "application/json; charset=utf-8")
		fmt.Fprint(w, `{ "response": "pong" }`)
	})
	fmt.Println("HTTP-сервер Vanguard OS на Go")
	fmt.Println("http://127.0.0.1:8080  (GET / и GET /ping)")
	fmt.Println("Стоп — закрыть это окно")
	// Ошибка слушателя (порт занят) — тоже в консоль, иначе окно закрылось
	// бы молча, и «сервер не работает» было бы нечем объяснить.
	if err := http.ListenAndServe("127.0.0.1:8080", nil); err != nil {
		fmt.Println("Сервер остановлен:", err)
	}
}
