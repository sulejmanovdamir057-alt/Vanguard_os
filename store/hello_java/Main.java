// Пример приложения формата apps/<id> на Java: ядро компилирует этот файл
// через `javac -encoding UTF-8 -d %TEMP%` и запускает отдельным процессом
// (javaw — без пустой консоли). Нужен JDK, не JRE: в JRE нет javac.
//
// Имя файла = имя public class (правило Java), поэтому вход в манифесте —
// Main.java. GUI на Swing, как store/hello_cs на WinForms: stdout у приложений
// оболочки закрыт (Stdio::null), печатать в консоль некому — а окно видно.
// Окно живёт, пока его не закроют; кнопка — System.exit, иначе JVM осиротеет
// после закрытия фрейма (EDT-поток жив сам по себе).
import javax.swing.JFrame;
import javax.swing.JLabel;
import javax.swing.JButton;
import javax.swing.SwingConstants;
import javax.swing.SwingUtilities;
import java.awt.event.ActionEvent;

public class Main {
    public static void main(String[] args) {
        // GUI-код должен подниматься на EDT — правило Swing, а не каприз:
        // иначе отрисовка и события мыши идут из разных потоков.
        SwingUtilities.invokeLater(() -> {
            JFrame frame = new JFrame("Привет из Java");
            JLabel label = new JLabel("Это Swing-окно Vanguard OS, собранное javac'ом", SwingConstants.CENTER);
            JButton bye = new JButton("Закрыть");
            bye.addActionListener((ActionEvent e) -> System.exit(0));
            frame.setLayout(new java.awt.BorderLayout(8, 8));
            frame.add(label, java.awt.BorderLayout.CENTER);
            frame.add(bye, java.awt.BorderLayout.SOUTH);
            frame.setSize(420, 160);
            // setLocationByPlatform — там, где система считает уместным (обычно
            // рядом с центром), без ручного расчёта координат.
            frame.setLocationByPlatform(true);
            frame.setDefaultCloseOperation(JFrame.EXIT_ON_CLOSE);
            frame.setVisible(true);
        });
    }
}
