// Выход в интернет на Go: приложение формата apps/<id>, ядро собирает этот
// файл через `go build -o %TEMP%` и запускает отдельным процессом. Только
// stdlib — одиночному входу go.mod не нужен, как у store/hello_go.
//
// Три узла, и первый — по голому IP (https://1.1.1.1, без DNS):
// провайдерский блок чаще всего рвёт именно резолвер, и без узла-исключения
// «интернета нет» и «DNS не работает» выглядели бы одинаково. msftconnecttest —
// классический HTTP-пробник NCSI самой Windows (HTTPS туда не годится:
// сертификат Akamai не покрывает этот хост). Дальше —
// DNS-резолв и публичный IP: единственная цифра, которую нельзя узнать без
// реально работающего соединения. Итог — словами ONLINE/OFFLINE.
package main

import (
	"fmt"
	"io"
	"net"
	"net/http"
	"strings"
	"time"
)

var client = &http.Client{Timeout: 8 * time.Second}

// Ошибка одной строкой: Go пишет длинные цепочки вида
// «Get "https://…": dial tcp: lookup …», а консоль узкая.
func oneLine(err error) string {
	s := err.Error()
	if i := strings.IndexByte(s, '\n'); i >= 0 {
		s = s[:i]
	}
	return s
}

func check(name, url string) bool {
	start := time.Now()
	resp, err := client.Get(url)
	if err != nil {
		fmt.Printf("   %-34s НЕТ   %s\n", name, oneLine(err))
		return false
	}
	// Тело почти не читаем (204/заголовок), но закрыть обязаны — иначе
	// соединение не вернётся в пул.
	io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))
	resp.Body.Close()
	fmt.Printf("   %-34s ОК    HTTP %d за %s\n",
		name, resp.StatusCode, time.Since(start).Round(time.Millisecond))
	return true
}

func main() {
	fmt.Println("Выход в интернет Vanguard OS (Go, только stdlib)")

	fmt.Println("1) узлы:")
	okIP := check("Cloudflare 1.1.1.1 (без DNS)", "https://1.1.1.1")
	okG := check("google.com generate_204 (DNS)", "https://www.google.com/generate_204")
	okM := check("msftconnecttest NCSI (HTTP)", "http://www.msftconnecttest.com/connecttest.txt")

	fmt.Println("2) DNS-резолв:")
	dnsOK := false
	if addrs, err := net.LookupHost("www.google.com"); err != nil {
		fmt.Println("   НЕТ  ", oneLine(err))
	} else {
		dnsOK = true
		fmt.Printf("   ОК    www.google.com → %s\n", strings.Join(addrs, ", "))
	}

	fmt.Println("3) публичный IP:")
	start := time.Now()
	if resp, err := client.Get("https://api.ipify.org"); err != nil {
		fmt.Println("   НЕТ  ", oneLine(err))
	} else {
		body, _ := io.ReadAll(io.LimitReader(resp.Body, 64))
		resp.Body.Close()
		fmt.Printf("   ОК    %s за %s\n",
			strings.TrimSpace(string(body)), time.Since(start).Round(time.Millisecond))
	}

	fmt.Println()
	switch {
	case okIP && !dnsOK:
		fmt.Println("ИТОГ: линия есть, DNS не работает")
	case okIP || okG || okM:
		fmt.Println("ИТОГ: интернет ЕСТЬ")
	default:
		fmt.Println("ИТОГ: интернета НЕТ")
	}
	// Окно живёт ещё 10 секунд — иначе консоль исчезла бы вместе с последней
	// строкой, и итог было бы не прочитать.
	fmt.Println("Окно закроется само через 10 секунд...")
	time.Sleep(10 * time.Second)
}
