// Сканер портов на Go: приложение формата apps/<id>, ядро собирает этот файл
// через `go build -o %TEMP%` и запускает отдельным процессом. Только stdlib —
// одиночному входу go.mod не нужен, как у store/hello_go.
//
// worker pool из 200 горутин обходит 127.0.0.1:1-65535 (TCP-дозвон 300 мс;
// localhost отвечает на закрытый порт мгновенным «connection refused», поэтому
// весь скан занимает секунды), плюс два внешних узла — видно, что машина
// наружу ходит. Порядок горутин произвольный — результат сортируется.
package main

import (
	"fmt"
	"net"
	"sort"
	"sync"
	"time"
)

func probe(addr string) bool {
	c, err := net.DialTimeout("tcp", addr, 300*time.Millisecond)
	if err != nil {
		return false
	}
	c.Close()
	return true
}

func main() {
	fmt.Println("Сканер портов Vanguard OS (Go)")

	fmt.Println("1) внешние узлы:")
	for _, addr := range []string{"1.1.1.1:443", "8.8.8.8:53"} {
		if probe(addr) {
			fmt.Printf("   %-12s ОТКРЫТ\n", addr)
		} else {
			fmt.Printf("   %-12s закрыт / нет маршрута\n", addr)
		}
	}

	fmt.Println("2) localhost 127.0.0.1, порты 1-65535 (200 горутин):")
	start := time.Now()
	var (
		mu   sync.Mutex
		wg   sync.WaitGroup
		open []int
		jobs = make(chan int, 1024)
	)
	for i := 0; i < 200; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for p := range jobs {
				if probe(fmt.Sprintf("127.0.0.1:%d", p)) {
					mu.Lock()
					open = append(open, p)
					mu.Unlock()
				}
			}
		}()
	}
	for p := 1; p <= 65535; p++ {
		jobs <- p
	}
	close(jobs)
	wg.Wait()
	sort.Ints(open)
	fmt.Printf("   за %.1f с, открыто %d: %v\n", time.Since(start).Seconds(), len(open), open)

	// Окно живёт ещё 10 секунд — иначе консоль исчезла бы вместе с последней
	// строкой вывода, и результат было бы не прочитать.
	fmt.Println("Окно закроется само через 10 секунд...")
	time.Sleep(10 * time.Second)
}
